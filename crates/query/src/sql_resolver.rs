// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/sql_resolver.cc, sql/sql_base.cc (setup_fields), sql/sql_union.cc (prepare), sql/item.cc
// (split_sum_func2), sql/item_subselect.cc (fix_fields).

//! Resolving a query: each clause in MySQL's order, since the order decides which error comes first.

mod fulltext;
mod rollup;
mod semijoin;
mod window;

pub(crate) use fulltext::non_aggregated_matches;

use crate::Resolver;
use crate::optimizer_switch::{OPTIMIZER_SWITCH_HYPERGRAPH_OPTIMIZER, OptimizerSwitch};
use crate::sql_base::*;
use crate::sql_lex::*;
use errors::*;
use handler::{FieldType, ItemResult};
use item::*;
use parser::IndexHintType;
use session::auth_acls::{INSERT_ACL, SELECT_ACL, UPDATE_ACL};
use session::{Reported, STACK_MIN_SIZE, Severity, Sqlcom};

pub const DEFAULT_WHERE: &str = "field list";

impl Resolver<'_> {
    // Query expressions.

    /// `Query_expression::prepare`
    pub fn prepare_expression(
        &mut self,
        expression: QueryExpressionId,
        added_options: u64,
        removed_options: u64,
    ) -> Result<(), Reported> {
        let saved = self.lex.current_query_block;
        let result = self.prepare_expression_inner(expression, added_options, removed_options);
        self.lex.current_query_block = saved;
        result?;
        self.lex[expression].prepared = true;
        Ok(())
    }

    fn prepare_expression_inner(
        &mut self,
        expression: QueryExpressionId,
        added_options: u64,
        removed_options: u64,
    ) -> Result<(), Reported> {
        let first = self.lex[expression].query_blocks[0];
        let context = self.lex[first].context.unwrap();
        self.lex[context].resolve_in_select_list = true;
        self.prepare_top_term(expression, added_options, removed_options)
    }

    /// `open_secondary_engine_tables`: what only another engine computes needs a table, and leave to use one.
    pub fn check_secondary_engine(&mut self) -> Result<(), Reported> {
        let Some(clause) = self.lex.only_in_secondary_engine else {
            return Ok(());
        };
        let tables = self.lex.query_tables.iter().filter(|&&t| self.has_table(t)).count();
        let can = match self.lex.sql_command {
            Sqlcom::Select => tables > 0,
            Sqlcom::InsertSelect | Sqlcom::CreateTable => tables > 1,
            _ => false,
        };
        match can && self.thd.variables.use_secondary_engine != 0 {
            true => Ok(()),
            false => Err(self.thd.my_error(ER_CANNOT_EXECUTE_IN_PRIMARY, &[clause.into()])),
        }
    }

    /// `find_and_set_offload_fail_reason`: no table here has a secondary engine.
    pub fn no_secondary_engine(&mut self) -> Reported {
        let why = if self.thd.in_active_multi_stmt_transaction() {
            "Query is part of a multi-statement transaction, which is not supported in secondary engines.".to_owned()
        } else {
            let first = self.lex.query_tables.iter().find(|&&t| self.has_table(t));
            let name = first.map_or(Vec::new(), |&t| {
                [&self.lex[t].db[..], b".", &self.lex[t].table_name].concat()
            });
            let name = String::from_utf8_lossy(&name);
            format!("You have not defined the secondary engine for at least one of the query tables [{name}].")
        };
        let why = format!("Reason: \"{why}\"");
        self.thd.my_error(ER_SECONDARY_ENGINE, &[why.as_str().into()])
    }

    // Query blocks.

    /// `Query_block::prepare`
    pub(crate) fn prepare_block(&mut self, block: QueryBlockId) -> Result<(), Reported> {
        let want_privilege = self.lex.want_privilege;
        let result = self.prepare_block_inner(block);
        self.lex.want_privilege = want_privilege;
        result
    }

    fn prepare_block_inner(&mut self, block: QueryBlockId) -> Result<(), Reported> {
        if self.lex[block].is_table_value_constructor {
            return self.prepare_values(block);
        }
        let rollup = self.lex[block].olap == OlapType::Rollup;
        if !rollup && self.lex[block].olap != OlapType::Unspecified {
            return Err(self.no_secondary_engine());
        }
        let expression = self.lex[block].master.unwrap();
        let nest = self.lex[block].table_nest.clone();
        self.propagate_nullability(&nest, false);

        // The columns that a derived table selects are marked when they are used, or all if it is materialized.
        let marks = !self.lex.derived_tables_processing || self.lex[expression].item.is_some();
        self.lex.mark_used_columns = if marks { MarkColumns::Read } else { MarkColumns::None };
        self.lex.want_privilege = if marks { SELECT_ACL } else { 0 };
        self.lex[block].is_item_list_lookup = false;
        self.setup_tables(block, true)?;
        if self.lex[block].table_func_count > 0 {
            return Err(self.not_supported("table functions"));
        }
        self.lex[block].is_item_list_lookup = true;
        if self.lex[block].leaf_tables.len() >= 2 {
            let context = self.lex[block].context.unwrap();
            self.setup_natural_join_row_types(&nest, context)?;
        }
        self.lex[block].sj_candidates = Some(Vec::new());

        self.lex[block].resolve_place = ResolvePlace::SelectList;
        if self.lex[block].with_wild > 0 {
            self.setup_wild(block)?;
        }
        self.setup_base_ref_items(block);
        self.setup_fields(block, true)?;
        self.lex[block].resolve_place = ResolvePlace::None;
        self.lex.want_privilege = SELECT_ACL;
        self.lex.mark_used_columns = MarkColumns::Read;

        let level = 1 << self.lex[block].nest_level;
        let saved_allow_sum_func = self.lex.allow_sum_func;
        let saved_deny_window_func = self.lex.deny_window_func;
        self.lex.allow_sum_func &= !level;
        self.lex.mark_used_columns = MarkColumns::Read;
        self.setup_conds(block)?;

        let all_fields_count = self.lex[block].fields.len();
        if !self.lex[block].group_list.is_empty() {
            self.setup_group(block)?;
        }
        self.lex[block].hidden_group_field_count = self.lex[block].fields.len() - all_fields_count;

        self.lex.allow_sum_func |= level;
        self.lex.deny_window_func |= level;
        if let Some(mut having) = self.lex[block].having_cond {
            self.lex.where_ = "having clause";
            self.lex[block].having_fix_field = true;
            self.lex[block].resolve_place = ResolvePlace::Having;
            self.fix_fields(&mut having)?;
            self.check_cols(having, 1)?;
            self.lex[block].having_fix_field = false;
            self.lex[block].resolve_place = ResolvePlace::None;
            self.lex[block].having_cond = Some(having);
        }
        if rollup {
            self.resolve_rollup(block)?;
        }
        if let Some(mut having) = self.lex[block].having_cond {
            if rollup {
                having = self.resolve_rollup_item(block, having)?;
            }
            if self.may_simplify(having) {
                having = self.simplify_const_condition(having)?.0;
            }
            self.lex[block].having_cond = Some(having);
        }
        self.lex.deny_window_func = saved_deny_window_func;
        if let Some(mut qualify) = self.lex[block].qualify_cond {
            if !self.thd.optimizer_switch(OPTIMIZER_SWITCH_HYPERGRAPH_OPTIMIZER) {
                let args = ["QUALIFY clause".into()];
                return Err(self.thd.my_error(ER_SUPPORTED_ONLY_WITH_HYPERGRAPH, &args));
            }
            self.lex.where_ = "qualify clause";
            self.lex[block].resolve_place = ResolvePlace::Qualify;
            self.fix_fields(&mut qualify)?;
            self.check_cols(qualify, 1)?;
            self.lex[block].resolve_place = ResolvePlace::None;
            if self.may_simplify(qualify) {
                qualify = self.simplify_const_condition(qualify)?.0;
            }
            self.lex[block].qualify_cond = Some(qualify);
            if self.lex[block].windows.is_empty() && !self.items[qualify].base.has(PROP_WINDOW_FUNCTION) {
                return Err(self.thd.my_error(ER_QUALIFY_WITHOUT_WINDOW_FUNCTION, &[]));
            }
        }

        let all_fields_count = self.lex[block].fields.len();
        if self.lex[block].is_ordered() {
            self.setup_order(block)?;
        }
        self.lex[block].hidden_order_field_count = self.lex[block].fields.len() - all_fields_count;
        if rollup && self.fulltext_uses_rollup_column(block) {
            return Err(self.thd.my_error(ER_FULLTEXT_WITH_ROLLUP, &[]));
        }
        self.resolve_limits(block)?;
        self.lex.allow_sum_func = saved_allow_sum_func;

        if self.lex[expression].item.is_some() && !self.lex.is_view_context_analysis() {
            self.remove_redundant_subquery_clauses(block);
        }
        let has_windows = !self.lex[block].windows.is_empty();
        // A function may name a window that is not there.
        if has_windows || !self.lex.windows.is_empty() {
            self.resolve_window_references(block)?;
        }
        if has_windows {
            self.setup_windows1(block)?;
        }
        if self.lex[block].is_ordered() {
            self.setup_order_final(block)?;
        }
        if self.lex[block].is_distinct() && self.lex[block].can_skip_distinct() {
            self.lex[block].remove_base_options(session::query_options::SELECT_DISTINCT);
        }
        self.lex[block].original_tables_map = self.lex[block].all_tables_map();

        if let Some(mut having) = self.lex[block].having_cond
            && self.items[having].base.has(PROP_AGGREGATION | PROP_GROUPING_FUNC)
        {
            self.lex[block].resolve_place = ResolvePlace::Having;
            self.split_sum_func2(block, &mut having, true)?;
            self.lex[block].resolve_place = ResolvePlace::None;
            self.lex[block].having_cond = Some(having);
        }
        if let Some(mut qualify) = self.lex[block].qualify_cond
            && self.items[qualify].base.has(PROP_AGGREGATION | PROP_WINDOW_FUNCTION)
        {
            self.split_sum_func2(block, &mut qualify, true)?;
            self.lex[block].qualify_cond = Some(qualify);
        }
        for sum in self.lex[block].inner_sum_func_list.clone() {
            // An aggregate of this block that stands in a subquery: it is computed here, and read there through a reference.
            self.split_inner_sum_func(block, sum);
        }
        if rollup {
            self.resolve_rollup_sums(block)?;
        }
        if !self.lex[block].ftfunc_list.is_empty() {
            self.lift_fulltext_from_having_to_select_list(block)?;
            self.setup_ftfuncs(block)?;
        }
        self.lex[block].sj_candidates = None;
        self.flatten_subqueries(block)?;
        if self.lex[block].is_explicitly_grouped() {
            self.check_grouping_args(block)?;
        }
        let transforms = !self.lex.is_view_context_analysis() && !self.lex[block].skip_local_transforms;
        if self.lex.outer_query_block(block).is_none() && transforms {
            self.apply_local_transforms(block)?;
        }
        if has_windows {
            self.eliminate_unused_windows(block);
        }
        if rollup {
            self.resolve_rollup_wfs(block)?;
        }
        Ok(())
    }

    /// `Query_block::prepare_values`: `VALUES ROW(…), ROW(…)`.
    fn prepare_values(&mut self, block: QueryBlockId) -> Result<(), Reported> {
        self.resolve_table_value_constructor_values(block)?;
        self.setup_tables(block, true)?;
        let count = self.lex[block].fields.len();
        if self.lex[block].is_ordered() {
            self.setup_order(block)?;
        }
        self.lex[block].hidden_order_field_count = self.lex[block].fields.len() - count;
        self.resolve_limits(block)?;
        let expression = self.lex[block].master.expect("it is part of a query");
        if self.lex[expression].item.is_some() && !self.lex.is_view_context_analysis() {
            self.remove_redundant_subquery_clauses(block);
        }
        Ok(())
    }

    /// `resolve_table_value_constructor_values`
    fn resolve_table_value_constructor_values(&mut self, block: QueryBlockId) -> Result<(), Reported> {
        let mut rows = self.lex[block].row_value_list.clone().expect("it has rows");
        let degree = rows[0].len();
        for (i, row) in rows.iter_mut().enumerate() {
            if row.len() != degree {
                return Err(self.thd.my_error(ER_WRONG_VALUE_COUNT_ON_ROW, &[(i as u64 + 1).into()]));
            }
            if row.is_empty() {
                return Err(self.thd.my_error(ER_TABLE_VALUE_CONSTRUCTOR_MUST_HAVE_COLUMNS, &[]));
            }
            for item in row {
                if matches!(self.items[*item].kind, ItemKind::DefaultValue(_)) {
                    return Err(self.thd.my_error(ER_TABLE_VALUE_CONSTRUCTOR_CANNOT_HAVE_DEFAULT, &[]));
                }
                self.fix_fields(item)?;
                self.check_cols(*item, 1)?;
                if self.items[*item].base.data_type == FieldType::Invalid {
                    self.items_context().propagate_own_type(*item)?;
                }
            }
        }
        let mut fields = rows[0].clone();
        if rows.len() > 1 {
            let context = self.lex[block].context.expect("every block has one");
            for (i, field) in fields.iter_mut().enumerate() {
                let mut of_column: Vec<_> = rows.iter().map(|row| row[i]).collect();
                let slot = self.items.add_slot(of_column[0]);
                self.lex[block].values_slots.push(slot);
                let ident = ItemIdent {
                    context: context.0,
                    ..Default::default()
                };
                let target = self.items.new_ref(slot, RefKind::Direct, ident);
                let mut base = ItemBase {
                    fixed: true,
                    collation: self.items[of_column[0]].base.collation,
                    ..Default::default()
                };
                self.items_context()
                    .aggregate_type(&mut base, "UNION", &mut of_column)?;
                base.nullable = of_column.iter().any(|&c| self.items[c].base.nullable);
                base.used_tables = RAND_TABLE_BIT;
                *field = self.items.add(Item {
                    base,
                    kind: ItemKind::ValuesColumn(target),
                });
            }
        }
        for (i, &field) in fields.iter().enumerate() {
            self.items[field].base.item_name.set(format!("column_{i}").as_bytes());
        }
        self.lex[block].fields = fields.clone();
        self.lex[block].row_value_list = Some(rows);
        self.setup_base_ref_items(block);
        for (i, field) in fields.into_iter().enumerate() {
            let slot = self.lex[block].base_ref_items[i];
            self.items.set_slot(slot, field);
        }
        Ok(())
    }

    /// `allow_merge_derived`: not in a subquery of a statement that changes rows.
    fn may_merge_derived(&self, block: QueryBlockId, expression: QueryExpressionId) -> bool {
        let Some(outer) = self
            .lex
            .outer_query_block(block)
            .filter(|_| self.lex[expression].item.is_some())
        else {
            return true;
        };
        match self.lex.outer_query_block(outer) {
            None => matches!(
                self.lex.sql_command,
                session::Sqlcom::Select | session::Sqlcom::SetOption
            ),
            Some(_) => self.lex[outer].allow_merge_derived,
        }
    }

    /// `propagate_nullability`: tables on the inner side of outer joins can be NULL-complemented.
    pub fn propagate_nullability(&mut self, nest: &[TableId], nullable: bool) {
        for &t in nest {
            let nullable = nullable || self.lex[t].outer_join;
            if nullable {
                self.lex[t].nullable = true;
            }
            if let Some(inner) = &self.lex[t].nested_join {
                let inner = inner.tables.clone();
                self.propagate_nullability(&inner, nullable);
            }
        }
    }

    /// `make_leaf_tables`
    fn make_leaf_tables(&self, tables: &[TableId], out: &mut Vec<TableId>) {
        for &t in tables {
            match &self.lex[t].merge_underlying_list {
                list if list.is_empty() => out.push(t),
                list => self.make_leaf_tables(list, out),
            }
        }
    }

    /// `Query_block::setup_tables`, `resolve_placeholder_tables`. Without `apply_semijoin` the views and derived tables keep their subqueries.
    pub fn setup_tables(&mut self, block: QueryBlockId, apply_semijoin: bool) -> Result<(), Reported> {
        let expression = self.lex[block].master.expect("it is part of a query");
        self.lex[block].allow_merge_derived = self.may_merge_derived(block, expression);
        let tables = self.lex[block].table_list.clone();
        self.setup_tables_of(block, &tables, false)?;
        self.resolve_placeholder_tables(block, apply_semijoin)
    }

    /// `Query_block::setup_tables` of these tables, which for INSERT is the one that it writes alone. `select_insert`: those that it reads follow.
    pub fn setup_tables_of(
        &mut self,
        block: QueryBlockId,
        tables: &[TableId],
        select_insert: bool,
    ) -> Result<(), Reported> {
        let hints = self.lex[block].opt_hints_qb;
        let mut leaves = Vec::new();
        self.make_leaf_tables(tables, &mut leaves);
        for (tableno, &t) in leaves.iter().enumerate() {
            if tableno as u32 >= MAX_TABLES {
                return Err(self.thd.my_error(ER_TOO_MANY_TABLES, &[MAX_TABLES.into()]));
            }
            self.lex[t].set_tableno(tableno as u32);
            if let Some(hints) = hints.filter(|_| self.lex[t].opt_hints_table.is_none()) {
                self.adjust_table_hints(hints, t);
            }
            if let Some(percentage) = self.lex[t].sampling_percentage {
                self.validate_tablesample(percentage)?;
            }
            if self.has_table(t) && !self.update_index_hint_maps(t) {
                self.process_index_hints(t)?;
            }
        }
        self.lex[block].leaf_tables = leaves;
        if let Some(hints) = hints.filter(|_| !select_insert) {
            self.check_unresolved_hints(hints);
        }
        Ok(())
    }

    /// `Table_ref::validate_tablesample_clause`
    fn validate_tablesample(&mut self, mut item: ItemId) -> Result<(), Reported> {
        self.fix_fields(&mut item)?;
        if self.items[item].base.data_type == FieldType::Invalid {
            return self.items_context().propagate_pinned_type(item, FieldType::Double);
        }
        let is_number = self.items[item].result_type() != ItemResult::String;
        let is_right = is_number
            && (!self.items[item].base.const_item()
                || (self.items_context().eval().val_real(item)?).is_some_and(|p| (0.0..=100.0).contains(&p)));
        match is_right {
            true => Ok(()),
            false => Err(self.thd.my_error(ER_TABLESAMPLE_PERCENTAGE, &[])),
        }
    }

    /// `Table_ref::process_index_hints`: the keys that may be used to read the table, to sort and to group.
    fn process_index_hints(&mut self, t: TableId) -> Result<(), Reported> {
        let share = self.table(t).share.clone();
        let keys = share.keys_in_use & share.visible_indexes & self.table(t).file.keys_in_use();
        // By the clauses join, group and order: what USE, FORCE and IGNORE name.
        let (mut used, mut forced, mut ignored) = ([0u64; 3], [0u64; 3], [0u64; 3]);
        let mut uses_none = [false; 3];
        for hint in self.lex[t].index_hints.clone() {
            let clauses = (0..3).filter(|i| hint.clause >> i & 1 != 0);
            let Some(name) = &hint.key_name else {
                for i in clauses {
                    (used[i], uses_none[i]) = (0, true);
                }
                continue;
            };
            let found = share.keys.iter().position(|k| same_name(k.name.as_bytes(), name));
            let Some(key) = found.filter(|&key| share.visible_indexes >> key & 1 != 0) else {
                let alias = self.lex[t].alias.clone();
                let args = [(&name[..]).into(), (&alias[..]).into()];
                return Err(self.thd.my_error(ER_KEY_DOES_NOT_EXITS, &args));
            };
            let keys = match hint.hint_type {
                IndexHintType::Force => &mut forced,
                IndexHintType::Ignore => &mut ignored,
                _ => &mut used,
            };
            clauses.for_each(|i| keys[i] |= 1 << key);
        }
        let is_named = |keys: &[u64; 3]| keys.iter().any(|&k| k != 0);
        if is_named(&forced) && (is_named(&used) || uses_none.contains(&true)) {
            return Err(self
                .thd
                .my_error(ER_WRONG_USAGE, &["USE INDEX".into(), "FORCE INDEX".into()]));
        }
        let of = |i: usize| {
            let named = used[i] | forced[i];
            let allowed = if named != 0 || uses_none[i] { named } else { !0 };
            keys & allowed & !ignored[i]
        };
        let r = &mut self.lex[t];
        (
            r.keys_in_use_for_query,
            r.keys_in_use_for_group_by,
            r.keys_in_use_for_order_by,
        ) = (of(0), of(1), of(2));
        (r.force_index, r.force_index_group, r.force_index_order) = (is_named(&forced), forced[1] != 0, forced[2] != 0);
        r.covering_keys = share.keys_for_keyread & r.keys_in_use_for_query;
        r.merge_keys = 0;
        Ok(())
    }

    /// `Query_block::setup_wild`
    fn setup_wild(&mut self, block: QueryBlockId) -> Result<(), Reported> {
        let mut place = 0;
        while place < self.lex[block].fields.len() {
            let id = self.lex[block].fields[place];
            let ItemKind::Asterisk { db, table, .. } = &self.items[id].kind else {
                place += 1;
                continue;
            };
            let (db, table) = (db.clone(), table.clone());
            let subquery = self.lex[self.lex[block].master.unwrap()].item;
            let in_exists = subquery.is_some_and(
                |s| matches!(&self.items[s].kind, ItemKind::Subselect(s) if matches!(s.kind, SubselectKind::Exists)),
            );
            if in_exists && self.lex[block].having_cond.is_none() {
                let mut one = Item::int(1, false, 21);
                one.base.item_name.set(b"Not_used");
                self.lex[block].fields[place] = self.items.add(one);
                place += 1;
            } else {
                place += self.insert_fields(block, db.as_deref(), table.as_deref(), place)?;
            }
        }
        self.lex[block].with_wild = 0;
        Ok(())
    }

    /// `Query_block::setup_base_ref_items`: a place for each item of the select list, and for every one that may be added to it.
    pub fn setup_base_ref_items(&mut self, block: QueryBlockId) {
        let b = &self.lex[block];
        let wanted = b.fields.len()
            + 2 * (b.order_list.len() + b.group_list.len())
            + b.n_sum_items
            + b.n_child_sum_items
            + b.select_n_having_items
            + b.select_n_where_fields
            + b.n_scalar_subqueries;
        if b.base_ref_items.len() < wanted {
            let nothing = self.items.add(Item::null());
            let first = self.items.add_slots(wanted as u32, nothing);
            self.lex[block].base_ref_items = (first.0..first.0 + wanted as u32).map(SlotId).collect();
        }
    }

    /// `setup_fields` of the select list.
    fn setup_fields(&mut self, block: QueryBlockId, split_sum_funcs: bool) -> Result<(), Reported> {
        let saved_mark = self.lex.mark_used_columns;
        let saved_allow_sum_func = self.lex.allow_sum_func;
        self.lex.allow_sum_func |= 1 << self.lex[block].nest_level;
        self.lex.where_ = DEFAULT_WHERE;
        let saved_lookup = std::mem::replace(&mut self.lex[block].is_item_list_lookup, false);
        self.lex[block].resolved_fields = 0;
        let count = self.lex[block].fields.len();
        for i in 0..count {
            // Splitting an aggregate puts hidden items in front.
            let place = self.lex[block].fields.len() - count + i;
            let mut item = self.lex[block].fields[place];
            self.fix_fields(&mut item)?;
            self.lex[block].fields[place] = item;
            self.check_cols(item, 1)?;
            let slot = self.lex[block].base_ref_items[i];
            self.items.set_slot(slot, item);
            self.lex[block].resolved_fields = i + 1;
            if self.items[item].base.data_type == FieldType::Invalid {
                self.items_context().propagate_own_type(item)?;
            }
            let base = &self.items[item].base;
            let is_aggregate = matches!(&self.items[item].kind, ItemKind::Sum(s) if s.window.is_none());
            if split_sum_funcs
                && !base.const_item()
                && (base.has(PROP_AGGREGATION) && !is_aggregate || base.has(PROP_WINDOW_FUNCTION))
            {
                self.split_sum_func(block, item)?;
            }
            let used = self.items[item].base.used_tables;
            self.lex[block].select_list_tables |= used;
        }
        self.lex[block].is_item_list_lookup = saved_lookup;
        self.lex.allow_sum_func = saved_allow_sum_func;
        self.lex.mark_used_columns = saved_mark;
        Ok(())
    }

    /// `setup_fields` of values that go to the columns `typed`, whose types parameters take.
    pub fn setup_values(&mut self, typed: &[ItemId], values: &mut [ItemId]) -> Result<(), Reported> {
        let block = self.lex.current();
        let saved_mark = std::mem::replace(&mut self.lex.mark_used_columns, MarkColumns::Read);
        let saved_want = std::mem::replace(&mut self.lex.want_privilege, SELECT_ACL);
        let saved_lookup = std::mem::replace(&mut self.lex[block].is_item_list_lookup, false);
        self.lex.where_ = DEFAULT_WHERE;
        let mut typed = typed.iter();
        for item in values {
            self.fix_fields(item)?;
            self.check_cols(*item, 1)?;
            let typed = typed.next();
            if self.items[*item].base.data_type == FieldType::Invalid {
                match typed {
                    Some(&column) => {
                        let to = TypeProperties::from(&self.items[column].base);
                        self.items_context().propagate_type(*item, to)?;
                    }
                    None => self.items_context().propagate_own_type(*item)?,
                }
            }
            let used = self.items[*item].base.used_tables;
            self.lex[block].select_list_tables |= used;
        }
        self.lex[block].is_item_list_lookup = saved_lookup;
        self.lex.want_privilege = saved_want;
        self.lex.mark_used_columns = saved_mark;
        Ok(())
    }

    /// `setup_fields` with `column_update`: columns that INSERT (`is_insert`) or UPDATE writes.
    pub fn setup_columns(&mut self, columns: &mut [ItemId], is_insert: bool) -> Result<(), Reported> {
        let block = self.lex.current();
        let saved_mark = std::mem::replace(&mut self.lex.mark_used_columns, MarkColumns::None);
        let want = if is_insert { INSERT_ACL } else { UPDATE_ACL };
        let saved_want = std::mem::replace(&mut self.lex.want_privilege, want);
        let saved_lookup = std::mem::replace(&mut self.lex[block].is_item_list_lookup, false);
        self.lex.where_ = DEFAULT_WHERE;
        for item in columns {
            self.fix_fields(item)?;
            self.check_cols(*item, 1)?;
            let Some((table, _)) = field_for_view_update(self.items, *item) else {
                let name = self.items[*item].base.item_name.as_bytes().to_vec();
                return Err(self.thd.my_error(ER_NONUPDATEABLE_COLUMN, &[(&name).into()]));
            };
            let t = &self.lex[table];
            let (possible, code, statement) = match is_insert {
                true => (t.insertable, ER_NON_INSERTABLE_TABLE, "INSERT"),
                false => (t.updatable, ER_NON_UPDATABLE_TABLE, "UPDATE"),
            };
            if !possible {
                let alias = self.lex[self.lex.top_table(table)].alias.clone();
                return Err(self.thd.my_error(code, &[(&alias[..]).into(), statement.into()]));
            }
            self.mark_fields_of(*item, MarkColumns::Write);
            let used = self.items[*item].base.used_tables;
            self.lex[block].select_list_tables |= used;
        }
        self.lex[block].is_item_list_lookup = saved_lookup;
        self.lex.want_privilege = saved_want;
        self.lex.mark_used_columns = saved_mark;
        Ok(())
    }

    /// `Query_block::setup_conds`
    pub fn setup_conds(&mut self, block: QueryBlockId) -> Result<(), Reported> {
        let saved_lookup = std::mem::replace(&mut self.lex[block].is_item_list_lookup, false);
        if let Some(mut cond) = self.lex[block].where_cond {
            self.lex[block].resolve_place = ResolvePlace::Condition;
            self.lex.where_ = "where clause";
            self.note_and_top(block, cond);
            self.fix_fields(&mut cond)?;
            self.check_cols(cond, 1)?;
            let mut cond = Some(cond);
            if self.may_simplify(cond.unwrap()) {
                let (simplified, value) = self.simplify_const_condition(cond.unwrap())?;
                cond = (!value).then_some(simplified);
            }
            self.lex[block].where_cond = cond;
            self.lex[block].resolve_place = ResolvePlace::None;
        }
        let nest = self.lex[block].table_nest.clone();
        self.setup_join_cond(block, &nest)?;
        self.lex[block].is_item_list_lookup = saved_lookup;
        Ok(())
    }

    /// `Query_block::setup_join_cond`
    fn setup_join_cond(&mut self, block: QueryBlockId, nest: &[TableId]) -> Result<(), Reported> {
        for &t in nest {
            if let Some(inner) = &self.lex[t].nested_join {
                let inner = inner.tables.clone();
                self.setup_join_cond(block, &inner)?;
            }
            let Some(mut cond) = self.lex[t].join_cond else {
                continue;
            };
            self.lex[block].resolve_place = ResolvePlace::JoinNest;
            self.lex[block].resolve_nest = Some(t);
            self.lex.where_ = "on clause";
            self.note_and_top(block, cond);
            self.fix_fields(&mut cond)?;
            self.check_cols(cond, 1)?;
            self.lex[block].cond_count += 1;
            if self.may_simplify(cond) {
                cond = self.simplify_const_condition(cond)?.0;
            }
            self.lex[t].join_cond = Some(cond);
            self.lex[block].resolve_place = ResolvePlace::None;
            self.lex[block].resolve_nest = None;
        }
        Ok(())
    }

    fn note_and_top(&mut self, block: QueryBlockId, cond: ItemId) {
        match &self.items[cond].kind {
            ItemKind::Cond(c) if c.is_and => c.list.clone().into_iter().for_each(|c| self.note_and_top(block, c)),
            ItemKind::Subselect(_) => self.lex[block].and_top_subqueries.push(cond),
            _ => {}
        }
    }

    /// Whether a condition is a constant that may be evaluated now: no parameter, no subquery, no stored function
    /// (`is_non_const_over_literals`).
    fn may_simplify(&self, cond: ItemId) -> bool {
        self.items[cond].base.const_item()
            && !self.lex.is_view_context_analysis()
            && !self
                .items
                .walk(cond, Walk::Postfix, &mut |items, id| match &items[id].kind {
                    ItemKind::Param(_) | ItemKind::Subselect(_) | ItemKind::Cache(_) | ItemKind::SpLocal { .. } => true,
                    ItemKind::Func(f) => f.imp.is_non_const_over_literals(),
                    _ => false,
                })
    }

    /// `simplify_const_condition`: a constant condition becomes TRUE or FALSE. Gives its value, too.
    fn simplify_const_condition(&mut self, cond: ItemId) -> Result<(ItemId, bool), Reported> {
        let value = self.eval_const_cond(cond)?;
        if !value && matches!(self.items[cond].kind, ItemKind::Literal(_)) {
            return Ok((cond, value));
        }
        Ok((self.items.add(Item::bool(value)), value))
    }

    /// `eval_const_cond`, with the handler for the SQL mode: a conversion that fails is an error in strict mode, a warning otherwise.
    fn eval_const_cond(&mut self, cond: ItemId) -> Result<bool, Reported> {
        Ok(self.items_context().eval().val_bool(cond)?.unwrap_or(false))
    }

    /// `Query_block::setup_group`
    fn setup_group(&mut self, block: QueryBlockId) -> Result<(), Reported> {
        self.lex.where_ = "group statement";
        for i in 0..self.lex[block].group_list.len() {
            let mut order = self.lex[block].group_list[i].clone();
            self.find_order_in_list(block, &mut order, true)?;
            let item = self.items.slot(order.item);
            self.lex[block].group_list[i] = order;
            let base = &self.items[item].base;
            if base.has(PROP_AGGREGATION | PROP_WINDOW_FUNCTION) {
                let name = item_full_name(self.items, item);
                return Err(self.thd.my_error(ER_WRONG_GROUP_FIELD, &[(&name).into()]));
            }
            if base.has(PROP_GROUPING_FUNC) {
                return Err(self.thd.my_error(ER_WRONG_GROUP_FIELD, &["GROUPING function".into()]));
            }
            if base.data_type == FieldType::Invalid {
                self.items_context().propagate_default_type(item, FieldType::Varchar)?;
            }
        }
        Ok(())
    }

    /// `setup_order`
    pub fn setup_order(&mut self, block: QueryBlockId) -> Result<(), Reported> {
        self.lex.where_ = "order clause";
        let expression = self.lex[block].master.unwrap();
        let for_set_operation = !self.lex.is_simple(expression) && self.lex.global_parameters(expression) == block;
        let is_aggregated = self.lex[block].is_grouped();
        for i in 0..self.lex[block].order_list.len() {
            let number = i as i32 + 1;
            self.lex[block].current_order_by_number = number;
            let mut order = self.lex[block].order_list[i].clone();
            self.find_order_in_list(block, &mut order, false)?;
            let item = self.items.slot(order.item);
            self.lex[block].order_list[i] = order;
            let base = &self.items[item].base;
            if base.has(PROP_AGGREGATION) && !is_aggregated && self.lex[block].m_agg_func_used {
                return Err(self.thd.my_error(ER_AGGREGATE_ORDER_NON_AGG_QUERY, &[number.into()]));
            }
            if for_set_operation && base.has(PROP_WINDOW_FUNCTION) {
                return Err(self.thd.my_error(ER_AGGREGATE_ORDER_FOR_UNION, &[number.into()]));
            }
            if base.data_type == FieldType::Invalid {
                self.items_context().propagate_default_type(item, FieldType::Varchar)?;
            }
        }
        Ok(())
    }

    /// `find_order_in_list`: settles an expression of ORDER BY or GROUP BY: a position in the select list, an alias or expression of it, or one of
    /// its own, which is added to the select list as a hidden item.
    fn find_order_in_list(
        &mut self,
        block: QueryBlockId,
        order: &mut Order,
        is_group_field: bool,
    ) -> Result<(), Reported> {
        let mut item = self.items.slot(order.item);
        let visible = |r: &Self| r.lex[block].fields.iter().filter(|&&i| !r.items[i].base.hidden).count();
        if let ItemKind::Literal(Literal {
            value: CachedValue::Int(position),
            typed: false,
            ..
        }) = self.items[item].kind
        {
            // Item::INT_ITEM: a position, which TRUE and FALSE are not.
            if position < 1 || position as usize > visible(self) {
                let name = item_full_name(self.items, item);
                return Err(self.bad_field(&name));
            }
            order.item = self.lex[block].base_ref_items[position as usize - 1];
            order.in_field_list = true;
            return Ok(());
        }
        if matches!(self.items[item].kind, ItemKind::Func(_)) {
            let saved = self.lex[block].group_fix_field;
            self.lex[block].group_fix_field |= is_group_field;
            self.fix_fields(&mut item)?;
            self.items.set_slot(order.item, item);
            self.check_cols(item, 1)?;
            self.lex[block].group_fix_field = saved;
        }
        let fields = self.lex[block].fields.clone();
        if let Some((place, counter, resolution)) = self.find_item_in_list(item, &fields)? {
            let is_name = (is_group_field || self.lex[block].window_order_fix_field)
                && matches!(self.items[item].kind, ItemKind::Field(_))
                || matches!(self.items[item].kind, ItemKind::Ref(_));
            let mut found = Found::Nothing;
            if resolution == Resolution::ResolvedBehindAlias && !self.items[item].base.fixed {
                self.fix_fields(&mut item)?;
                self.items.set_slot(order.item, item);
            }
            if is_name {
                let first = self.lex[block].table_list.first().copied();
                found = self.find_field_in_tables(item, first, None, REPORT_NO_ERRORS)?;
            }
            let selected = fields[place];
            let is_same = match found {
                Found::Nothing => true,
                Found::BaseField(table, i) => {
                    matches!(&self.items[selected].kind, ItemKind::Field(f) if f.table == Some(table) && f.field_index == i)
                }
                Found::ViewField(view) => match (&self.items[selected].kind, &self.items[view].kind) {
                    (ItemKind::Ref(a), ItemKind::Ref(b)) => a.target == b.target,
                    _ => false,
                },
            };
            if is_same {
                order.item = self.lex[block].base_ref_items[counter];
                order.in_field_list = true;
                if resolution == Resolution::ResolvedAgainstAlias && found == Found::Nothing {
                    order.used_alias = self.items[self.items.slot(order.item)].base.item_name.name.clone();
                }
                return Ok(());
            }
            if !self.lex[block].window_order_fix_field {
                // GROUP BY takes the column, not the alias of the same name.
                let name = item_ident(self.items, item)
                    .map(|i| i.field_name.clone())
                    .unwrap_or_default();
                self.warn_non_unique(&name);
            }
        }
        for (counter, &other) in fields.iter().filter(|&&i| !self.items[i].base.hidden).enumerate() {
            if let ItemKind::Ref(r) = &self.items[other].kind
                && matches!(r.kind, RefKind::View { .. })
                && self.items.eq(item, self.items.ref_item(r))
            {
                order.item = self.lex[block].base_ref_items[counter];
                order.in_field_list = true;
                return Ok(());
            }
        }

        order.in_field_list = false;
        let saved = std::mem::replace(&mut self.lex[block].group_fix_field, is_group_field);
        let result = self.fix_fields(&mut item).and_then(|()| self.check_cols(item, 1));
        self.lex[block].group_fix_field = saved;
        self.items.set_slot(order.item, item);
        result?;
        if !self.items[item].base.const_for_execution() {
            order.item = self.add_hidden_item(block, item);
        }
        Ok(())
    }

    /// `Query_block::setup_order_final`
    fn setup_order_final(&mut self, block: QueryBlockId) -> Result<(), Reported> {
        if self.lex[block].is_implicitly_grouped() && !self.lex.is_view_context_analysis() {
            // One row needs no order.
            self.empty_order_list(block);
            return Ok(());
        }
        for i in 0..self.lex[block].order_list.len() {
            let item = self.items.slot(self.lex[block].order_list[i].item);
            if matches!(&self.items[item].kind, ItemKind::Sum(s) if s.window.is_none()) {
                continue;
            }
            if self.items[item].base.has(PROP_AGGREGATION | PROP_WINDOW_FUNCTION) {
                self.split_sum_func(block, item)?;
            }
        }
        Ok(())
    }

    /// `Query_block::empty_order_list`
    fn empty_order_list(&mut self, block: QueryBlockId) {
        self.lex[block].order_list.clear();
        let hidden = std::mem::take(&mut self.lex[block].hidden_order_field_count);
        self.lex[block].fields.drain(..hidden);
    }

    /// `Query_block::remove_redundant_subquery_clauses`: clauses that cannot change what the predicate around the subquery says.
    fn remove_redundant_subquery_clauses(&mut self, block: QueryBlockId) {
        let subquery = self.lex[self.lex[block].master.unwrap()].item.unwrap();
        let ItemKind::Subselect(s) = &self.items[subquery].kind else {
            return;
        };
        let b = &self.lex[block];
        let is_scalar = s.kind == SubselectKind::SingleRow;
        let mut remove_limit = false;
        if is_scalar && b.has_limit() {
            if !(b.m_limit_1 && b.is_implicitly_grouped()) {
                return;
            }
            remove_limit = true;
        }
        if b.is_ordered() {
            self.empty_order_list(block);
        }
        if remove_limit {
            self.lex[block].select_limit = None;
        }
        if is_scalar {
            return;
        }
        if self.lex[block].is_distinct() {
            self.lex[block].remove_base_options(session::query_options::SELECT_DISTINCT);
        }
        let b = &self.lex[block];
        let has_grouping = b.fields.iter().any(|&i| self.items[i].base.has(PROP_GROUPING_FUNC));
        if b.is_grouped() && !b.m_agg_func_used && b.having_cond.is_none() && b.windows.is_empty() && !has_grouping {
            self.lex[block].group_list.clear();
            let hidden = std::mem::take(&mut self.lex[block].hidden_group_field_count);
            self.lex[block].fields.drain(..hidden);
        }
    }

    /// `Query_block::resolve_limits`
    pub fn resolve_limits(&mut self, block: QueryBlockId) -> Result<(), Reported> {
        let limits = [self.lex[block].offset_limit, self.lex[block].select_limit];
        for mut item in limits.into_iter().flatten() {
            self.fix_fields(&mut item)?;
            if self.items[item].base.data_type == FieldType::Invalid {
                self.items_context().propagate_pinned_type(item, FieldType::Longlong)?;
                self.items[item].base.unsigned_flag = true;
            }
        }
        if let [None, Some(limit)] = limits
            && self.items[limit].base.const_item()
        {
            self.lex[block].m_limit_1 = self.items_context().eval().val_int(limit)? == Some(1);
        }
        Ok(())
    }

    // Aggregates inside expressions.

    /// `split_sum_func`: an aggregate or window function inside an expression becomes a hidden item of the select list, and the
    /// expression refers to it; so do the columns beside it, which have to be the ones of the group.
    fn split_sum_func(&mut self, block: QueryBlockId, item: ItemId) -> Result<(), Reported> {
        for (i, mut child) in self.items.children(item).into_iter().enumerate() {
            let before = child;
            self.split_sum_func2(block, &mut child, true)?;
            if child != before {
                self.items.set_child(item, i, child);
            }
        }
        Ok(())
    }

    /// `Item::split_sum_func2`
    fn split_sum_func2(
        &mut self,
        block: QueryBlockId,
        item: &mut ItemId,
        skip_registered: bool,
    ) -> Result<(), Reported> {
        let id = *item;
        let base = &self.items[id].base;
        let kind = &self.items[id].kind;
        let is_window = matches!(kind, ItemKind::Sum(s) if s.window.is_some());
        let (is_aggregate, from_inside) = match kind {
            ItemKind::Sum(s) if s.window.is_none() => (true, s.aggr_query_block != s.base_query_block),
            _ => (false, false),
        };
        if is_aggregate && skip_registered && from_inside {
            // `inner_sum_func_list` has it.
            return Ok(());
        }
        let functype = match kind {
            ItemKind::Func(f) => Some(f.imp.functype()),
            _ => None,
        };
        if functype == Some(Functype::RollupGroupItem) {
            return Ok(());
        }
        let is_grouping = functype == Some(Functype::Grouping);
        if (base.has(PROP_AGGREGATION | PROP_WINDOW_FUNCTION | PROP_GROUPING_FUNC)
            && !is_aggregate
            && !is_window
            && !is_grouping)
            || matches!(functype, Some(Functype::Isnotnulltest | Functype::TrigCond))
            || matches!(kind, ItemKind::Row(_))
        {
            return match kind {
                ItemKind::Ref(_) => Ok(()),
                _ => self.split_sum_func(block, id),
            };
        }
        let is_plain_ref = matches!(kind, ItemKind::Ref(r) if !matches!(r.kind, RefKind::View { .. }));
        if base.const_for_execution() || is_plain_ref || matches!(kind, ItemKind::Subselect(_)) {
            return Ok(());
        }
        *item = self.refer_to_split(block, id);
        if is_window {
            self.split_sum_func(block, id)?;
        }
        Ok(())
    }

    /// Makes sure that `id` is computed with the select list of `block`, and gives a reference to it (`Item_aggregate_ref`).
    fn refer_to_split(&mut self, block: QueryBlockId, id: ItemId) -> ItemId {
        let hidden = self.items[id].base.hidden;
        let count = self.lex[block].fields.len();
        let slots = &self.lex[block].base_ref_items[..count];
        let slot = match slots.iter().find(|&&s| self.items.slot(s) == id) {
            Some(&slot) => slot,
            None => self.add_hidden_item(block, id),
        };
        let (base_block, depended_from) = match &self.items[id].kind {
            ItemKind::Sum(s) if s.window.is_none() => (
                s.base_query_block.unwrap(),
                s.aggr_query_block.filter(|_| s.aggr_query_block != s.base_query_block),
            ),
            _ => (block, None),
        };
        let ident = ItemIdent {
            context: self.lex[base_block].context.unwrap().0,
            field_name: self.items[id].base.item_name.name.clone().unwrap_or_default(),
            depended_from,
            ..Default::default()
        };
        let reference = self.items.new_ref(slot, RefKind::Aggregate, ident);
        self.items[reference].base.hidden = hidden;
        reference
    }

    /// `split_sum_func2` for an aggregate that stands in a subquery but belongs to `block`: everything that held it holds the reference now.
    fn split_inner_sum_func(&mut self, block: QueryBlockId, sum: ItemId) {
        let mut holders = Vec::new();
        for i in 0..self.items.len() {
            let id = ItemId(i);
            for (place, child) in self.items.children(id).into_iter().enumerate() {
                if child == sum && !matches!(self.items[id].kind, ItemKind::Ref(_)) {
                    holders.push((id, place));
                }
            }
        }
        let reference = self.refer_to_split(block, sum);
        for (id, place) in holders {
            self.items.set_child(id, place, reference);
        }
        let mut inner = match &self.items[sum].kind {
            ItemKind::Sum(s) => s.base_query_block,
            _ => None,
        };
        while let Some(b) = inner.filter(|&b| b != block) {
            for f in 0..self.lex[b].fields.len() {
                if self.lex[b].fields[f] == sum {
                    self.lex[b].fields[f] = reference;
                }
            }
            for s in self.lex[b].base_ref_items.clone() {
                if self.items.slot(s) == sum {
                    self.items.set_slot(s, reference);
                }
            }
            if self.lex[b].having_cond == Some(sum) {
                self.lex[b].having_cond = Some(reference);
            }
            inner = self.lex.outer_query_block(b);
        }
    }

    // Transformations.

    /// The subqueries of a value that stands in no query, as in SET or a stored program: each is the outermost query here.
    pub fn optimize_lone_subqueries(&mut self, block: QueryBlockId) -> Result<(), Reported> {
        for query in self.lex[block].inner_query_expressions.clone() {
            if self.lex[query].optimized {
                continue;
            }
            for inner in self.lex[query].query_blocks.clone() {
                self.lex.current_query_block = Some(inner);
                self.apply_local_transforms(inner)?;
            }
            self.lex.current_query_block = Some(block);
            self.optimize_expression(query)?;
        }
        Ok(())
    }

    /// `Query_block::apply_local_transforms`: those of the inner queries first.
    pub fn apply_local_transforms(&mut self, block: QueryBlockId) -> Result<(), Reported> {
        for expression in self.lex[block].inner_query_expressions.clone() {
            for inner in self.lex[expression].query_blocks.clone() {
                self.lex.current_query_block = Some(inner);
                self.apply_local_transforms(inner)?;
            }
        }
        self.lex.current_query_block = Some(block);
        let mut nest = std::mem::take(&mut self.lex[block].table_nest);
        let mut cond = self.lex[block].where_cond;
        self.simplify_joins(block, &mut nest, true, false, &mut cond)?;
        self.record_join_nest_info(block, &nest);
        self.lex[block].where_cond = cond;
        self.lex[block].table_nest = nest;
        if (self.lex[block].is_distinct() || self.lex[block].is_grouped())
            && self.thd.variables.sql_mode & session::MODE_ONLY_FULL_GROUP_BY != 0
        {
            self.check_only_full_group_by(block)?;
        }
        if self.lex.outer_query_block(block).is_none() {
            self.push_conditions_to_derived_tables(block)?;
        }
        Ok(())
    }

    /// `Query_block::simplify_joins`: an outer join whose NULL-complemented rows WHERE refuses is an inner one, and conditions of inner joins belong to
    /// WHERE.
    fn simplify_joins(
        &mut self,
        block: QueryBlockId,
        list: &mut Vec<TableId>,
        top: bool,
        in_sj: bool,
        cond: &mut Option<ItemId>,
    ) -> Result<(), Reported> {
        let straight_join = self.lex[block].active_options & session::query_options::SELECT_STRAIGHT_JOIN != 0;
        let mut prev: Option<TableId> = None;
        for &t in list.iter() {
            let (used_tables, not_null_tables);
            if let Some(nest) = &mut self.lex[t].nested_join {
                let mut inner = std::mem::take(&mut nest.tables);
                let in_sj = in_sj || self.lex[t].is_sj_or_aj_nest;
                if self.lex[t].join_cond.is_some() {
                    let mut join_cond = self.lex[t].join_cond;
                    self.simplify_joins(block, &mut inner, false, in_sj, &mut join_cond)?;
                    self.lex[t].join_cond = join_cond;
                }
                let nest = self.lex[t].nested_join.as_mut().unwrap();
                nest.used_tables = 0;
                nest.not_null_tables = 0;
                self.simplify_joins(block, &mut inner, top, in_sj, cond)?;
                let nest = self.lex[t].nested_join.as_mut().unwrap();
                nest.tables = inner;
                (used_tables, not_null_tables) = (nest.used_tables, nest.not_null_tables);
            } else {
                used_tables = self.lex[t].map;
                not_null_tables = cond.map_or(0, |c| self.items[c].base.not_null_tables);
            }
            if let Some(embedding) = self.lex[t].embedding {
                let nest = self.lex[embedding].nested_join.as_mut().unwrap();
                nest.used_tables |= used_tables;
                nest.not_null_tables |= not_null_tables;
            }
            if !self.lex[t].outer_join || used_tables & not_null_tables != 0 {
                self.lex[t].outer_join = false;
                if let Some(join_cond) = self.lex[t].join_cond.take() {
                    *cond = Some(match *cond {
                        None => join_cond,
                        Some(c) => {
                            let mut both = self.items.new_cond(true, vec![c, join_cond]);
                            self.items.apply_is_true(both);
                            self.fix_fields(&mut both)?;
                            both
                        }
                    });
                }
            }
            if !top {
                continue;
            }
            // Which tables have to be read before this one.
            if let Some(join_cond) = self.lex[t].join_cond {
                let needed = self.items[join_cond].base.used_tables;
                let embedding = self.lex[t].embedding;
                let own = embedding.map_or(0, |e| self.lex[e].nested_join.as_ref().unwrap().used_tables);
                self.lex[t].dep_tables = (self.lex[t].dep_tables | needed) & !own;
                if let Some(e) = embedding {
                    self.lex[e].join_cond_dep_tables |= needed;
                }
            }
            if let Some(p) = prev {
                if self.lex[p].straight || straight_join {
                    self.lex[p].dep_tables |= used_tables;
                }
                if let Some(join_cond) = self.lex[p].join_cond {
                    let join_cond_deps = self.lex[t].join_cond_dep_tables;
                    self.lex[p].dep_tables |= join_cond_deps;
                    let own = match &self.lex[p].nested_join {
                        Some(nest) => nest.used_tables,
                        None => self.lex[p].map,
                    };
                    let pseudo = INNER_TABLE_BIT | OUTER_REF_TABLE_BIT | RAND_TABLE_BIT;
                    if self.items[join_cond].base.used_tables & !pseudo & !own & used_tables == 0 {
                        self.lex[p].dep_tables |= used_tables;
                    }
                }
            }
            prev = Some(t);
        }

        // Parentheses that no longer mean anything.
        let mut i = 0;
        while i < list.len() {
            let t = list[i];
            let is_sj_nest = self.lex[t].is_sj_nest() && !in_sj;
            if !is_sj_nest
                && self.lex[t].join_cond.is_none()
                && let Some(nest) = &self.lex[t].nested_join
            {
                let inner = nest.tables.clone();
                let (embedding, join_list, deps) =
                    (self.lex[t].embedding, self.lex[t].join_list, self.lex[t].dep_tables);
                for &u in &inner {
                    self.lex[u].embedding = embedding;
                    self.lex[u].join_list = join_list;
                    self.lex[u].dep_tables |= deps;
                }
                list.splice(i..=i, inner);
                continue;
            }
            i += 1;
        }
        Ok(())
    }

    /// `Query_block::record_join_nest_info`
    fn record_join_nest_info(&mut self, block: QueryBlockId, nest: &[TableId]) {
        for &t in nest {
            let Some(inner) = &self.lex[t].nested_join else {
                if self.lex[t].join_cond.is_some() {
                    let map = self.lex[t].map;
                    self.lex[block].outer_join |= map;
                }
                continue;
            };
            let (tables, used_tables) = (inner.tables.clone(), inner.used_tables);
            self.record_join_nest_info(block, &tables);
            if self.lex[t].is_sj_or_aj_nest {
                self.lex[t].sj_inner_tables = used_tables;
                self.lex[block].sj_nests.push(t);
            }
            if self.lex[t].join_cond.is_some() {
                self.lex[block].outer_join |= used_tables;
            }
        }
    }

    // Subqueries as items.

    /// `Item_subselect::fix_fields` and that of its subclasses.
    pub(crate) fn fix_subselect(&mut self, item: &mut ItemId) -> Result<(), Reported> {
        self.thd.check_stack_overrun(STACK_MIN_SIZE)?;
        let id = *item;
        let ItemKind::Subselect(s) = &self.items[id].kind else {
            unreachable!("the caller looked");
        };
        let (expression, kind) = (s.query, s.kind);
        match kind {
            SubselectKind::SingleRow => {}
            SubselectKind::Exists => self.lex.where_ = "EXISTS subquery",
            _ => self.lex.where_ = "IN/ALL/ANY subquery",
        }
        let saved_where = self.lex.where_;
        if !self.lex[expression].prepared {
            self.prepare_expression(expression, session::query_options::SELECT_NO_UNLOCK, 0)?;
        }
        self.lex.where_ = saved_where;
        if let SubselectKind::In { left, .. } | SubselectKind::AllAny { left, .. } = kind {
            let mut fixed = left;
            self.fix_fields(&mut fixed)?;
            self.items.set_child(id, 0, fixed);
        }
        let columns = {
            let global = self.lex.global_parameters(expression);
            let fields = &self.lex[global].fields;
            fields
                .iter()
                .copied()
                .filter(|&i| !self.items[i].base.hidden)
                .collect::<Vec<_>>()
        };
        let mut nullable = false;
        let mut used = self.lex[expression].subquery_used_tables;
        for &block in &self.lex[expression].query_blocks.clone() {
            let mut inner = self.lex[block].has_tables();
            self.lex.walk_block(self.items, block, &mut |items, i| {
                inner |= items[i].base.used_tables & !OUTER_REF_TABLE_BIT != 0;
                false
            });
            if inner {
                used |= INNER_TABLE_BIT;
            }
            nullable |= self.lex[block].fields.iter().any(|&i| self.items[i].base.nullable);
        }
        if self.lex[expression].uncacheable & UNCACHEABLE_RAND != 0 {
            used |= RAND_TABLE_BIT;
        }
        let possibly_empty = !self.lex[expression]
            .query_blocks
            .iter()
            .any(|&b| self.guaranteed_one_row(b));
        let is_max_min = matches!(&self.items[id].kind, ItemKind::Subselect(s) if s.max_min.is_some());
        if kind == SubselectKind::SingleRow && !is_max_min {
            let simple = !possibly_empty && !self.lex.is_view_context_analysis() && self.lex.is_simple(expression);
            if let (true, &[field]) = (simple, &columns[..])
                && !self.items[field].base.has(PROP_AGGREGATION | PROP_WINDOW_FUNCTION)
            {
                *item = self.reduce_subquery(id, expression, field)?;
                return Ok(());
            }
        }
        let mut is_row = false;
        let shown = columns.first().map(|&c| self.items[c].base.clone());
        let Item { base, kind: item_kind } = &mut self.items[id];
        let ItemKind::Subselect(s) = item_kind else {
            unreachable!("it still is one");
        };
        s.columns = columns.len() as u32;
        s.query_tables = used;
        match kind {
            SubselectKind::SingleRow => {
                if let (Some(column), 1) = (shown, columns.len()) {
                    let name = base.item_name.clone();
                    base.set_data_type_from_item(&column);
                    base.item_name = name;
                    base.nullable = column.nullable || possibly_empty;
                } else {
                    base.nullable = possibly_empty || nullable;
                    is_row = true;
                }
            }
            SubselectKind::Exists => {
                base.set_data_type_bool();
                base.nullable = false;
            }
            SubselectKind::In { .. } | SubselectKind::AllAny { .. } => {
                base.set_data_type_bool();
                base.nullable |= nullable;
            }
        }
        base.used_tables |= used;
        base.accum_properties |= PROP_SUBQUERY;
        base.fixed = true;
        if is_row {
            let caches: Vec<ItemId> = columns.iter().map(|&c| self.items.new_cache(c)).collect();
            for (&cache, &column) in caches.iter().zip(&columns) {
                self.items[cache].base.nullable = possibly_empty || self.items[column].base.nullable;
            }
            if let ItemKind::Subselect(s) = &mut self.items[id].kind {
                s.columns_of_row = caches;
            }
            return Ok(());
        }
        if let SubselectKind::In { left, .. } | SubselectKind::AllAny { left, .. } = kind {
            let left = self.items[left].base.clone();
            let base = &mut self.items[id].base;
            base.used_tables |= left.used_tables;
            base.nullable |= left.nullable;
            base.accum_properties |= left.accum_properties;
            let cols = columns.len() as u32;
            let left = self.items.children(id)[0];
            let is_in = matches!(kind, SubselectKind::In { .. });
            let of_left = if is_in { self.items.cols(left) } else { 1 };
            if of_left != cols {
                return Err(self.thd.my_error(ER_OPERAND_COLUMNS, &[of_left.into()]));
            }
            if let SubselectKind::AllAny { .. } = kind
                && cols != 1
            {
                return Err(self.thd.my_error(ER_OPERAND_COLUMNS, &[1u32.into()]));
            }
        }
        if let (SubselectKind::Exists, ItemKind::Subselect(s)) = (kind, &mut self.items[id].kind) {
            // `bool_simplify`: it is never NULL.
            s.value_transform = match s.value_transform {
                BoolTest::Identity | BoolTest::IsTrue | BoolTest::NotFalse => BoolTest::IsTrue,
                BoolTest::Negated | BoolTest::IsFalse | BoolTest::NotTrue => BoolTest::IsFalse,
            };
        }
        if kind == SubselectKind::SingleRow || self.lex.is_view_context_analysis() {
            return Ok(());
        }
        if self.is_semijoin_candidate(id) {
            if let ItemKind::Subselect(s) = &mut self.items[id].kind {
                s.strategy = SubqueryStrategy::Semijoin;
            }
            return Ok(());
        }
        self.transform_subselect(item)?;
        if *item != id {
            let (name, hidden) = (self.items[id].base.item_name.clone(), self.items[id].base.hidden);
            let base = &mut self.items[*item].base;
            (base.item_name, base.hidden) = (name, hidden);
            return self.fix_fields(item);
        }
        self.items.update_used_tables(id);
        Ok(())
    }

    /// `(SELECT x)` is `x` (the end of `Item_singlerow_subselect::fix_fields`).
    fn reduce_subquery(
        &mut self,
        id: ItemId,
        expression: QueryExpressionId,
        field: ItemId,
    ) -> Result<ItemId, Reported> {
        let inner = self.lex[expression].query_blocks[0];
        let outer = self.lex[expression].outer_query_block.expect("it is a subquery");
        if self.lex.is_explain {
            let number = self.lex[inner].select_number;
            self.thd
                .push_warning(Severity::Note, ER_SELECT_REDUCED, &[number.into()]);
        }
        let base = &self.items[id].base;
        let (name, hidden) = (base.item_name.clone(), base.hidden);
        if name.name.is_some() {
            self.items[field].base.item_name = name;
        }
        self.items[field].base.hidden = hidden;
        if let ItemKind::Subselect(s) = &self.items[field].kind {
            let query = s.query;
            self.lex[query].explain_marker = self.lex[expression].explain_marker;
        }
        self.exclude_level(outer, expression);
        self.merge_contexts(outer, inner);
        self.fix_after_pullout(outer, inner);
        Ok(field)
    }

    /// `guaranteed_one_row`: a query without FROM, WHERE and the like.
    fn guaranteed_one_row(&self, block: QueryBlockId) -> bool {
        let b = &self.lex[block];
        !b.has_tables()
            && b.where_cond.is_none()
            && b.having_cond.is_none()
            && b.qualify_cond.is_none()
            && b.olap == OlapType::Unspecified
            && b.offset_limit.is_none()
            && (!b.has_limit() || b.m_limit_1)
    }

    /// `and_conds`
    pub(crate) fn and_conds(&mut self, a: ItemId, b: ItemId) -> ItemId {
        self.items.new_cond(true, vec![a, b])
    }
}
