// Copyright (c) 2022, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/query_term.cc, sql/sql_union.cc (Query_result_union, Query_expression::prepare, optimize, create_access_paths).

//! Set operations: the tree of queries, the tables that their rows meet in, and how the whole is read.

use crate::access_path::{AccessPath, AccessPathKind, MaterializeOperand, MaterializePath, StreamPath};
use crate::sql_lex::*;
use crate::sql_tmp_table::{TempTableParam, TmpTableRequest};
use crate::{HA_POS_ERROR, Resolver};
use errors::*;
use handler::{GeometryType, NOT_NULL_FLAG, TmpTableOperation};
use item::item_cmpfunc::ItemFuncIsnull;
use item::*;
use session::query_options::*;
use session::{Reported, Sqlcom};
use std::sync::Arc;

impl QueryTermType {
    /// `operator_string`
    fn operator_string(self) -> &'static str {
        match self {
            QueryTermType::QueryBlock => "query block",
            QueryTermType::Unary => "result",
            QueryTermType::Intersect => "intersect",
            QueryTermType::Except => "except",
            QueryTermType::Union => "union",
        }
    }
}

impl QueryTerm {
    /// `has_mixed_distinct_operators`
    fn has_mixed_distinct_operators(&self) -> bool {
        self.last_distinct > 0 && self.last_distinct < self.children.len() - 1
    }
}

impl Lex {
    /// `can_materialize_directly_into_result`: a set operation without an order of its own can write into the table of who reads it.
    pub(crate) fn can_materialize_directly_into_result(&self, expression: QueryExpressionId) -> bool {
        !self.is_simple(expression) && self[self.global_parameters(expression)].order_list.is_empty()
    }

    fn top_term(&self, expression: QueryExpressionId) -> QueryTermId {
        self[expression].query_term.expect("the query expression is complete")
    }

    /// `get_unit_column_types`, `types_array`
    pub(crate) fn column_types(&self, items: &Items, term: QueryTermId) -> Vec<ItemId> {
        let t = &self[term];
        match t.term_type {
            QueryTermType::QueryBlock => self.visible_fields(items, t.query_block),
            QueryTermType::Unary => self.column_types(items, t.children[0]),
            _ => t.types.clone(),
        }
    }

    pub(crate) fn visible_fields(&self, items: &Items, block: QueryBlockId) -> Vec<ItemId> {
        let fields = self[block].fields.iter().copied();
        fields.filter(|&f| !items[f].base.hidden).collect()
    }

    /// `get_field_list`: what the plan of a query gives for each row.
    pub fn get_field_list(&self, expression: QueryExpressionId) -> &[ItemId] {
        let block = &self[self.global_parameters(expression)];
        match &block.join {
            Some(join) if !join.current_fields.is_empty() => &join.current_fields,
            _ => &block.fields,
        }
    }
}

impl Resolver<'_> {
    pub fn visible_fields(&self, block: QueryBlockId) -> Vec<ItemId> {
        self.lex.visible_fields(self.items, block)
    }

    /// A temporary table for the rows of a query.
    pub fn new_table_of_rows(&mut self, expression: QueryExpressionId) -> Result<TableId, Reported> {
        let types = self.lex.column_types(self.items, self.lex.top_term(expression));
        self.new_result_table(&types)
    }

    /// A temporary table for rows of these items that no name in the statement means.
    pub fn new_result_table(&mut self, items: &[ItemId]) -> Result<TableId, Reported> {
        let block = self.lex.current();
        let mut param = TempTableParam {
            allow_group_via_temp_table: true,
            ..Default::default()
        };
        let request = TmpTableRequest {
            fields: items,
            save_sum_fields: true,
            all_columns: true,
            rows_limit: HA_POS_ERROR,
            ..Default::default()
        };
        self.create_tmp_table(block, &mut param, request, &mut Default::default())
    }

    /// `Query_result_union::create_result_table`: `operation` is the one whose rows it takes. `None`: a plain table.
    pub(crate) fn create_result_table(
        &mut self,
        table: TableId,
        block: QueryBlockId,
        types: &[ItemId],
        is_distinct: bool,
        operation: Option<QueryTermId>,
        alias: &str,
        no_primary_key: bool,
    ) -> Result<(), Reported> {
        let mut param = TempTableParam {
            allow_group_via_temp_table: true,
            skip_create_table: true,
            no_primary_key,
            ..Default::default()
        };
        if let Some(term) = operation.map(|t| &self.lex[t]) {
            match term.term_type {
                QueryTermType::Intersect | QueryTermType::Except => {
                    param.operation = match term.term_type {
                        QueryTermType::Intersect => TmpTableOperation::Intersect,
                        _ => TmpTableOperation::Except,
                    };
                    param.last_operation_is_distinct = term.last_distinct > 0;
                    param.force_hash_field_for_unique = true;
                }
                _ => param.force_hash_field_for_unique = term.has_mixed_distinct_operators(),
            }
        }
        let request = TmpTableRequest {
            fields: types,
            distinct: is_distinct,
            save_sum_fields: true,
            all_columns: true,
            select_options: self.lex[block].active_options,
            rows_limit: HA_POS_ERROR,
            alias,
            ..Default::default()
        };
        self.create_tmp_table_as(table, block, &mut param, request, &mut Default::default())
    }

    /// `Query_expression::prepare`, after what does not depend on the kind of query.
    pub(crate) fn prepare_top_term(
        &mut self,
        expression: QueryExpressionId,
        mut added_options: u64,
        removed_options: u64,
    ) -> Result<(), Reported> {
        let term = self.lex.top_term(expression);
        if !self.lex.is_simple(expression) {
            let t = &self.lex[term];
            let into_table = matches!(self.lex.sql_command, Sqlcom::InsertSelect | Sqlcom::ReplaceSelect)
                && self.lex.unit == Some(expression);
            let materialized = t.term_type != QueryTermType::Union
                || t.last_distinct > 0
                || !self.lex[t.query_block].order_list.is_empty()
                || into_table;
            self.lex[term].is_materialized = materialized;
            added_options &= !OPTION_BUFFER_RESULT;
        }
        self.prepare_query_term(expression, term, added_options, removed_options)
    }

    /// `prepare_query_term`: the operands first, then the table of their rows and the block that orders and limits them.
    fn prepare_query_term(
        &mut self,
        expression: QueryExpressionId,
        term: QueryTermId,
        added_options: u64,
        removed_options: u64,
    ) -> Result<(), Reported> {
        let block = self.lex[term].query_block;
        let session = self.thd.variables.option_bits;
        let term_type = self.lex[term].term_type;
        if term_type == QueryTermType::QueryBlock {
            self.lex[block].make_active_options(session, added_options | SELECT_NO_UNLOCK, removed_options);
            self.lex.current_query_block = Some(block);
            let derived = self.lex[expression].derived_table;
            if self.lex[expression].first_recursive == Some(block) {
                let table = derived.expect("only a common table expression is recursive");
                let outer = self.lex[table].query_block;
                self.lex.current_query_block = outer;
                self.setup_materialized_derived_tmp_table(table)?;
                self.lex.current_query_block = Some(block);
            }
            if let Some(reference) = self.lex[block].recursive_reference {
                self.substitute_recursive_reference(reference)?;
            }
            self.prepare_block(block)?;
            let b = &self.lex[block];
            if b.recursive_reference.is_some() && (b.is_grouped() || !b.windows.is_empty()) {
                let alias = self.lex[derived.expect("it is one")].alias.clone();
                return Err(self
                    .thd
                    .my_error(ER_CTE_RECURSIVE_FORBIDS_AGGREGATION, &[(&alias[..]).into()]));
            }
            return Ok(());
        }
        let own = added_options & (OPTION_FOUND_ROWS | OPTION_BUFFER_RESULT);
        self.lex[block].make_active_options(session, own | OPTION_NO_CONST_TABLES | SELECT_NO_UNLOCK, 0);
        let children = self.lex[term].children.clone();
        if self.lex[term].parent.is_some() {
            self.lex[term].is_materialized = true;
        }
        let is_unary = term_type == QueryTermType::Unary;
        if term_type == QueryTermType::Except && self.lex[term].first_distinct == usize::MAX {
            self.lex[expression].contains_except_all = true;
        }
        let is_top_recursive = self.lex[term].parent.is_none() && self.lex[expression].first_recursive.is_some();
        let is_recursive = |lex: &Lex, t: QueryTermId| {
            lex[t].term_type == QueryTermType::QueryBlock && lex[lex[t].query_block].recursive_reference.is_some()
        };
        let contributing: Vec<_> = children
            .iter()
            .copied()
            .filter(|&c| !is_recursive(self.lex, c))
            .collect();
        let mut nullable: Vec<bool> = Vec::new();
        for (i, &child) in children.iter().enumerate() {
            self.prepare_query_term(expression, child, added_options, removed_options)?;
            let types = self.lex.column_types(self.items, child);
            if i == 0 {
                nullable = types
                    .iter()
                    .map(|&t| self.items[t].base.nullable || is_top_recursive)
                    .collect();
            } else if types.len() != nullable.len() {
                return Err(self.thd.my_error(ER_WRONG_NUMBER_OF_COLUMNS_IN_SELECT, &[]));
            } else {
                for (known, &t) in nullable.iter_mut().zip(&types) {
                    match term_type {
                        QueryTermType::Union => *known |= self.items[t].base.nullable,
                        QueryTermType::Intersect => *known &= self.items[t].base.nullable,
                        _ => {}
                    }
                }
            }
            if !is_unary && i + 1 == contributing.len() {
                self.prepare_type_holders(term, &contributing, &nullable)?;
            }
        }
        self.create_operands_table(term)?;
        if !is_unary {
            for (i, &nullable) in nullable.iter().enumerate() {
                self.set_result_nullable(term, i, nullable);
            }
        }
        let table = self.lex[term].result_table.expect("it was just made");
        if self.lex[term].is_materialized {
            let context = self.lex[block].context.expect("every block has one");
            let c = &mut self.lex[context];
            c.table_list = Some(table);
            (c.first_name_resolution_table, c.last_name_resolution_table) = (Some(table), Some(table));
            c.resolve_in_select_list = true;
            self.lex[table].join_list = JoinList::Block(block);
            self.lex[block].table_nest = vec![table];
            self.lex.current_query_block = Some(block);
            self.prepare_block(block)?;
        } else {
            self.resolve_limits(block)?;
        }
        // `check_joined_types`
        if self.lex[term].parent.is_none() {
            for t in self.lex.column_types(self.items, term) {
                let base = &self.items[t].base;
                if base.result_type() == handler::ItemResult::String && base.collation.derivation == Derivation::None {
                    return Err(self.thd.my_error(ER_CANT_AGGREGATE_NCOLLATIONS, &["UNION".into()]));
                }
            }
        }
        Ok(())
    }

    fn set_result_nullable(&mut self, term: QueryTermId, i: usize, nullable: bool) {
        let (table, block) = (
            self.lex[term].result_table.expect("it was made"),
            self.lex[term].query_block,
        );
        let item = self.lex[block].fields[i];
        self.items[item].base.nullable = nullable;
        let is_union = self.lex[term].term_type == QueryTermType::Union;
        let table = &mut self.tables[table];
        let column = i + table.hidden_field_count as usize;
        let field = &mut Arc::make_mut(&mut table.share).fields[column];
        if nullable {
            field.flags &= !NOT_NULL_FLAG;
        } else if is_union {
            field.flags |= NOT_NULL_FLAG;
        }
    }

    /// `Query_term::create_tmp_table`: the table that takes the rows of all operands, and the items that read it.
    fn create_operands_table(&mut self, term: QueryTermId) -> Result<(), Reported> {
        let block = self.lex[term].query_block;
        let table = self.lex.add_table_ref(TableRef {
            query_block: Some(block),
            internal_tmp_table: true,
            set_operation: Some(term),
            ..Default::default()
        });
        let types = self.lex.column_types(self.items, term);
        let distinct = self.lex[term].last_distinct > 0;
        let alias = format!("<{} temporary>", self.lex[term].term_type.operator_string());
        self.create_result_table(table, block, &types, distinct, Some(term), &alias, false)?;
        self.lex[term].result_table = Some(table);
        self.lex[table].effective_algorithm = ViewAlgorithm::Undefined;
        self.lex[block].table_list = vec![table];
        self.lex[table].set_tableno(0);
        let context = self.lex[block].context.expect("every block has one");
        let first = self.tables[table].hidden_field_count;
        let count = self.tables[table].share.fields.len() as u16;
        let fields = (first..count).map(|i| self.new_field_item(context, table, i));
        self.lex[block].fields = fields.collect();
        // The columns are not named after it.
        self.lex[table].alias = alias.as_bytes().into();
        Ok(())
    }

    /// `prepare_type_holders`: what type holds the values of all operands. Where the result of INTERSECT or EXCEPT cannot be NULL, operands
    /// need not give NULL either.
    fn prepare_type_holders(
        &mut self,
        term: QueryTermId,
        contributing: &[QueryTermId],
        nullable: &[bool],
    ) -> Result<(), Reported> {
        let columns: Vec<_> = contributing
            .iter()
            .map(|&c| self.lex.column_types(self.items, c))
            .collect();
        let term_type = self.lex[term].term_type;
        let mut types = Vec::new();
        for (i, &nullable) in nullable.iter().enumerate() {
            let mut of_column: Vec<ItemId> = columns.iter().map(|c| c[i]).collect();
            for (&child, &item) in contributing.iter().zip(&of_column) {
                if term_type != QueryTermType::Union && !nullable && self.items[item].base.nullable {
                    // Of a set operation the type stands for a column of its result.
                    let block = self.lex[child].query_block;
                    let item = match self.items[item].kind {
                        ItemKind::TypeHolder(..) => self.lex.visible_fields(self.items, block)[i],
                        _ => item,
                    };
                    self.refuse_null(block, item)?;
                }
            }
            let first = &self.items[of_column[0]].base;
            let mut base = ItemBase {
                item_name: first.item_name.clone(),
                collation: first.collation,
                fixed: true,
                ..Default::default()
            };
            let name = term_type.operator_string().to_uppercase();
            self.items_context().aggregate_type(&mut base, &name, &mut of_column)?;
            base.nullable = nullable;
            // `set_typelib`: an ENUM or SET is that of the one branch that is not NULL.
            let with_values = of_column.iter().find(|&&item| self.items.typelib(item).is_some());
            let like = match base.data_type {
                handler::FieldType::Enum | handler::FieldType::Set => *with_values.unwrap_or(&of_column[0]),
                _ => of_column[0],
            };
            let geometry_type = self.items.geometry_type(like);
            let is_same = |&item: &ItemId| self.items.geometry_type(item) == geometry_type;
            let geometry_type = if of_column.iter().all(is_same) {
                geometry_type
            } else {
                GeometryType::Geometry
            };
            types.push(self.items.add(Item {
                base,
                kind: ItemKind::TypeHolder(like, geometry_type),
            }));
        }
        self.lex[term].types = types;
        Ok(())
    }

    /// Adds `item IS NOT NULL` to WHERE, or to HAVING if it is an aggregate.
    fn refuse_null(&mut self, block: QueryBlockId, item: ItemId) -> Result<(), Reported> {
        let is_grouped = self.items[item].base.has(PROP_AGGREGATION | PROP_WINDOW_FUNCTION);
        let mut operand = item;
        if is_grouped {
            let place = self
                .lex
                .visible_fields(self.items, block)
                .iter()
                .position(|&f| f == item);
            let slot = self.lex[block].base_ref_items[place.expect("it is selected")];
            let ident = ItemIdent {
                context: self.lex[block].context.expect("every block has one").0,
                field_name: self.items[item].base.item_name.as_bytes().into(),
                ..Default::default()
            };
            operand = self.items.new_ref(slot, RefKind::Direct, ident);
        }
        let mut cond = self
            .items
            .add(Item::func(Box::new(ItemFuncIsnull::new(true)), [operand]));
        self.fix_fields(&mut cond)?;
        let own = match is_grouped {
            true => self.lex[block].having_cond,
            false => self.lex[block].where_cond,
        };
        if let Some(own) = own {
            cond = self.and_conds(own, cond);
            self.fix_fields(&mut cond)?;
        }
        match is_grouped {
            true => self.lex[block].having_cond = Some(cond),
            false => self.lex[block].where_cond = Some(cond),
        }
        Ok(())
    }

    // Plans.

    /// `ConvertItemsToCopy`: the visible items of a query go to the visible columns of a table.
    pub(crate) fn convert_items_to_copy(&self, fields: &[ItemId], table: TableId) -> Vec<(ItemId, u16)> {
        let first = self.tables[table].hidden_field_count;
        let visible = fields.iter().copied().filter(|&f| !self.items[f].base.hidden);
        visible.enumerate().map(|(i, f)| (f, first + i as u16)).collect()
    }

    fn join_path(&self, block: QueryBlockId) -> AccessPath {
        let join = self.lex[block].join.as_ref().expect("the query was optimized");
        join.root_access_path.clone().expect("the query was optimized")
    }

    /// `setup_materialize_query_block`
    fn setup_materialize_query_block(
        &self,
        block: QueryBlockId,
        path: AccessPath,
        table: TableId,
    ) -> MaterializeOperand {
        let fields = match &self.lex[block].join {
            Some(join) if !join.current_fields.is_empty() => &join.current_fields,
            _ => &self.lex[block].fields,
        };
        let copy = self.convert_items_to_copy(fields, table);
        let mut operand = MaterializeOperand::single(path, block, Some(copy));
        operand.is_recursive_reference = self.lex[block].recursive_reference.is_some();
        operand
    }

    /// `setup_materialize_set_op`
    pub(crate) fn setup_materialize_set_op(
        &self,
        term: QueryTermId,
        table: TableId,
        union_distinct_only: bool,
        calc_found_rows: bool,
    ) -> Vec<MaterializeOperand> {
        let t = &self.lex[term];
        let mut operands = Vec::new();
        for (idx, &child) in t.children.iter().enumerate() {
            let deduplicates = idx <= t.last_distinct || t.term_type != QueryTermType::Union;
            let block = self.lex[child].query_block;
            let path = match self.lex[child].term_type {
                QueryTermType::QueryBlock => self.join_path(block),
                _ => {
                    let path = self.make_set_op_access_path(child, None, None, calc_found_rows);
                    path.expect("an operand has a plan")
                }
            };
            let mut operand = self.setup_materialize_query_block(block, path, table);
            operand.first_distinct = t.first_distinct;
            operand.operand_idx = idx;
            operand.total_operands = t.children.len();
            operand.disable_deduplication_by_hash_field = t.has_mixed_distinct_operators() && !deduplicates;
            operands.push(operand);
            if idx == t.last_distinct && idx > 0 && union_distinct_only {
                break;
            }
        }
        operands
    }

    /// `add_materialized_access_path`: `term` is the one whose block reads the table.
    fn add_materialized_access_path(
        &self,
        term: QueryTermId,
        operands: Vec<MaterializeOperand>,
        table: TableId,
        limit_rows: u64,
    ) -> AccessPath {
        let block = self.lex[term].query_block;
        let path = MaterializePath {
            operands,
            table,
            table_path: self.join_path(block),
            cte: None,
            unit: None,
            ref_slice: None,
            rematerialize: true,
            reset_with_join: false,
            limit_rows,
            reject_multiple_rows: false,
            invalidators: Vec::new(),
            invalidator_names: Vec::new(),
            subquery_cost: 0.0,
            subquery_rows: 0.0,
        };
        self.finish_materialization(path)
    }

    /// `make_set_op_access_path`. Paths that can be read one after the other go to `union_all`, if it is given.
    fn make_set_op_access_path(
        &self,
        term: QueryTermId,
        parent: Option<QueryTermId>,
        mut union_all: Option<&mut Vec<(AccessPath, QueryBlockId)>>,
        calc_found_rows: bool,
    ) -> Option<AccessPath> {
        let t = &self.lex[term];
        let table_of = |term: QueryTermId| self.lex[term].result_table.expect("it was resolved");
        match t.term_type {
            QueryTermType::QueryBlock => {
                let parent = parent.expect("the caller is the operation around it");
                let operands = self.setup_materialize_set_op(parent, table_of(parent), false, calc_found_rows);
                return Some(self.add_materialized_access_path(parent, operands, table_of(parent), HA_POS_ERROR));
            }
            QueryTermType::Unary => {
                let path = self.make_set_op_access_path(t.children[0], Some(term), None, calc_found_rows)?;
                let Some(parent) = parent else {
                    return Some(path);
                };
                let operand = self.setup_materialize_query_block(t.query_block, path, table_of(parent));
                return Some(self.add_materialized_access_path(parent, vec![operand], table_of(parent), HA_POS_ERROR));
            }
            _ => {}
        }
        let mut path = None;
        let table = table_of(term);
        if t.is_materialized {
            let operands = self.setup_materialize_set_op(term, table, union_all.is_some(), calc_found_rows);
            let b = &self.lex[t.query_block];
            let push_limit_down = t.term_type == QueryTermType::Union && b.order_list.is_empty() && !calc_found_rows;
            let limit_rows = match push_limit_down {
                true => b.limit_with_offset,
                false => HA_POS_ERROR,
            };
            path = Some(self.add_materialized_access_path(term, operands, table, limit_rows));
            if let (Some(all), Some(path)) = (&mut union_all, &path) {
                all.push((path.clone(), t.query_block));
            }
        }
        if let Some(all) = union_all {
            let start = if t.last_distinct == 0 { 0 } else { t.last_distinct + 1 };
            for &child in &t.children[start..] {
                let block = self.lex[child].query_block;
                let child_path = match self.lex[child].term_type {
                    QueryTermType::QueryBlock => self.join_path(block),
                    _ => self.make_set_op_access_path(child, None, None, calc_found_rows)?,
                };
                let operand = self.setup_materialize_query_block(block, child_path, table);
                let stream = StreamPath {
                    child: operand.path,
                    block,
                    table,
                    items_to_copy: operand.items_to_copy.expect("it was given"),
                    ref_slice: None,
                };
                all.push((AccessPath::stream(stream), block));
            }
        } else if let Some(parent) = parent
            && let Some(own) = path.take()
        {
            let operand = self.setup_materialize_query_block(t.query_block, own, table_of(parent));
            return Some(self.add_materialized_access_path(parent, vec![operand], table_of(parent), HA_POS_ERROR));
        }
        path
    }

    /// `Query_expression::create_access_paths`
    pub(crate) fn create_access_paths(&mut self, expression: QueryExpressionId) {
        let term = self.lex.top_term(expression);
        let block = self.lex[term].query_block;
        if self.lex.is_simple(expression) {
            let join = self.lex[block].join.as_mut().expect("it was optimized");
            self.lex[expression].root_access_path = join.root_access_path.clone();
            return;
        }
        let first = self.lex[expression].query_blocks[0];
        let calc_found_rows = self.lex[first].active_options & OPTION_FOUND_ROWS != 0;
        let streaming = self.lex[block].order_list.is_empty() && !self.lex[term].is_materialized;
        let mut path;
        if streaming {
            let mut parts = Vec::new();
            self.make_set_op_access_path(term, None, Some(&mut parts), calc_found_rows);
            path = if parts.len() == 1 {
                parts.pop().expect("there is one").0
            } else {
                let sum = |f: fn(&AccessPath) -> f64| parts.iter().map(|(p, _)| f(p)).sum::<f64>();
                let (rows, cost) = (sum(|p| p.num_output_rows), sum(|p| p.cost));
                let mut path = AccessPath::new(AccessPathKind::Append { children: parts }, rows);
                path.cost = cost;
                path
            };
            let (limit, offset) = (
                self.lex[expression].select_limit_cnt,
                self.lex[expression].offset_limit_cnt,
            );
            if (limit != HA_POS_ERROR || offset != 0) && self.lex[term].last_distinct == 0 {
                path = path.limit_offset(limit, offset, calc_found_rows, false);
            }
        } else {
            let made = self.make_set_op_access_path(term, None, None, calc_found_rows);
            path = made.expect("a set operation has a plan");
        }
        self.lex[expression].root_access_path = Some(path);
    }

    /// `optimize_query_term`: the blocks that read the results of set operations.
    pub(crate) fn optimize_query_term(
        &mut self,
        expression: QueryExpressionId,
        term: QueryTermId,
    ) -> Result<(), Reported> {
        let t = &self.lex[term];
        if t.term_type == QueryTermType::QueryBlock {
            return Ok(());
        }
        let (block, children) = (t.query_block, t.children.clone());
        let is_read = t.is_materialized;
        self.lex.current_query_block = Some(block);
        self.set_limit(expression, block)?;
        self.lex[block].limit_with_offset = self.lex[expression].select_limit_cnt;
        if is_read {
            self.optimize_block(expression, block)?;
            // IN asks for one row once the plan is made.
            self.set_limit(expression, block)?;
            self.lex[block].limit_with_offset = self.lex[expression].select_limit_cnt;
        }
        children
            .into_iter()
            .try_for_each(|child| self.optimize_query_term(expression, child))
    }

    /// `contributes_to_rowcount_estimate`: not the right side of INTERSECT and EXCEPT.
    pub(crate) fn contributes_to_rowcount(&self, expression: QueryExpressionId, block: QueryBlockId) -> bool {
        fn find(lex: &Lex, term: QueryTermId, block: QueryBlockId) -> Option<bool> {
            let t = &lex[term];
            if t.term_type == QueryTermType::QueryBlock {
                return (t.query_block == block).then_some(true);
            }
            let is_filter = matches!(t.term_type, QueryTermType::Intersect | QueryTermType::Except);
            (t.children.iter().enumerate()).find_map(|(i, &c)| Some(find(lex, c, block)? && !(is_filter && i > 0)))
        }
        find(self.lex, self.lex.top_term(expression), block).unwrap_or(true)
    }
}

/// `Query_result_union::send_data`: the values of a query as a row of a table from `new_result_table`, which goes to the disk when it is full.
pub fn send_row(cx: &mut EvalContext, table: TableId, fields: &[ItemId]) -> Result<(), Reported> {
    store_row(cx, table, fields)?;
    match cx.tables[table].ha_write_row(cx.thd) {
        Ok(()) => Ok(()),
        Err(error) => crate::iterators::move_to_disk(cx, table, &[], error, true, false).map(|_| ()),
    }
}

/// Puts the values of a query into the record of a table from `new_result_table`.
fn store_row(cx: &mut EvalContext, table: TableId, fields: &[ItemId]) -> Result<(), Reported> {
    let first = cx.tables[table].hidden_field_count as usize;
    let share = cx.tables[table].share.clone();
    for (&item, field) in fields.iter().zip(&share.fields[first..]) {
        let _ = cx.save_in_field(item, field, Place::Table(table, 0), Saving::default());
        cx.thd.check_error()?;
    }
    Ok(())
}
