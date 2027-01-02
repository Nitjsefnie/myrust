// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/sql_delete.cc, sql/parse_tree_nodes.cc (PT_delete).

//! DELETE from one table and from several.

use crate::sql_data_change::{SingleTablePlan, check_sql_safe_update, for_each_row, print_error, rows_at};
use crate::sql_foreign_key_constraint::{FkDmlType, check_all_child_fk_ref};
use crate::sql_insert::end_scans;
use crate::sql_select::SqlCmdDml;
use crate::sql_trigger::{has_triggers, mark_fields, process_triggers};
use crate::thread_tables::{partition_names, unique_table, update_non_unique_table_error};
use binlog::session_log::{logs_rows, mark_row_image};
use dd::{EnumActionTiming, EnumEventType};
use errors::*;
use handler::*;
use item::{EvalContext, ItemId, Items, TableId};
use parser::{DELETE_IGNORE, DELETE_LOW_PRIORITY, DELETE_QUICK, DeleteTables, PtDelete, TableIdent};
use protocol::Protocol;
use query::{
    BINLOG_STMT_UNSAFE_LIMIT, Executor, MarkColumns, ModType, ModificationPlan, NewTable, ParseContext, ParsingContext,
    QueryResult, Resolver, same_table_name,
};
use session::query_options::{OPTION_BUFFER_RESULT, OPTION_QUICK, SELECT_NO_JOIN_CACHE, SELECT_NO_UNLOCK};
use session::{Reported, Severity, Sqlcom, Thd};
use std::collections::BTreeSet;

/// `lex->sql_command` of a tree.
pub fn sql_command(delete: &PtDelete) -> Sqlcom {
    match delete.tables {
        DeleteTables::Single { .. } => Sqlcom::Delete,
        DeleteTables::Multi { .. } => Sqlcom::DeleteMulti,
    }
}

/// `Sql_cmd_delete`
struct SqlCmdDelete {
    multitable: bool,
}

/// `PT_delete::make_cmd`
pub fn make_cmd(r: &mut Resolver, tree: PtDelete) -> Result<Box<dyn SqlCmdDml>, Reported> {
    r.lex.sql_command = sql_command(&tree);
    r.lex.ignore = tree.opt_delete_options & DELETE_IGNORE != 0;
    let block = r.lex.current();
    let mut pc = ParseContext::new(block);
    if tree.opt_delete_options & DELETE_QUICK != 0 {
        r.lex[block].add_base_options(OPTION_QUICK);
    }
    if let Some(with) = tree.with_clause {
        r.contextualize_with(&pc, *with)?;
    }
    let low_priority = tree.opt_delete_options & DELETE_LOW_PRIORITY != 0;
    let (lock_type, mdl_type) = if low_priority {
        (ThrLockType::WriteLowPriority, MdlType::SharedWriteLowPrio)
    } else {
        (ThrLockType::WriteDefault, MdlType::SharedWrite)
    };
    let new_table = |table: TableIdent, alias: Option<Box<[u8]>>, is_name_of_alias: bool| NewTable {
        name: Some(table),
        alias,
        lock_type,
        mdl_type,
        updating: true,
        is_name_of_alias,
        find_cte: true,
        ..Default::default()
    };
    let multitable = matches!(tree.tables, DeleteTables::Multi { .. });
    let context = r.lex[block].context.expect("every block has one");
    let mut targets = Vec::new();
    match tree.tables {
        DeleteTables::Single {
            table_ident,
            opt_table_alias,
            opt_use_partition,
        } => {
            let alias = opt_table_alias.map(|a| a.as_bytes().into());
            let table = r.add_table_to_list(block, new_table(table_ident, alias, false))?;
            r.lex[table].partition_names = partition_names(opt_use_partition);
            r.lex.add_joined_table(block, table);
        }
        DeleteTables::Multi {
            table_list,
            join_table_list,
        } => {
            for target in table_list {
                targets.push(r.add_table_to_list(block, new_table(target, None, true))?);
            }
            r.lex[block].table_list.clear();
            r.lex.query_tables.clear();
            for table in join_table_list {
                r.contextualize_table(&mut pc, table)?;
            }
        }
    }
    let first = r.lex[block].table_list.first().copied();
    r.lex[context].table_list = first;
    r.lex[context].first_name_resolution_table = first;
    let where_cond = r.itemize_clause(&mut pc, tree.opt_where_clause, ParsingContext::Where)?;
    r.lex[block].where_cond = where_cond;
    r.contextualize_order_and_limit(&mut pc, tree.opt_order_clause.map(|o| *o), None)?;
    if let Some(limit) = tree.opt_delete_limit_clause {
        r.lex[block].select_limit = Some(r.itemize(&mut pc, limit)?);
        r.lex.binlog_stmt_flags |= BINLOG_STMT_UNSAFE_LIMIT;
    }
    for target in targets {
        let table = multi_delete_table_match(r, target)?;
        r.lex[table].updating = true;
        r.lex[table].lock_type = lock_type;
        r.lex[table].mdl_type = mdl_type;
    }
    r.contextualize_hints(block, tree.opt_hints)?;
    Ok(Box::new(SqlCmdDelete { multitable }))
}

/// `multi_delete_table_match`: the table of FROM that a target names.
fn multi_delete_table_match(r: &mut Resolver, target: TableId) -> Result<TableId, Reported> {
    let block = r.lex.current();
    let mut found = None;
    let t = &r.lex[target];
    for &table in &r.lex[block].table_list {
        let e = &r.lex[table];
        if t.is_fqtn && e.is_alias {
            continue;
        }
        let same = if !t.is_fqtn && e.is_alias {
            same_table_name(&t.alias, &e.alias)
        } else {
            same_table_name(&t.table_name, &e.table_name) && t.db == e.db
        };
        if !same {
            continue;
        }
        if found.is_some() {
            let alias = e.alias.clone();
            return Err(r.thd.my_error(ER_NONUNIQ_TABLE, &[(&alias[..]).into()]));
        }
        found = Some(table);
    }
    let name = t.table_name.clone();
    found.ok_or_else(|| {
        r.thd
            .my_error(ER_UNKNOWN_TABLE, &[(&name[..]).into(), "MULTI DELETE".into()])
    })
}

impl SqlCmdDml for SqlCmdDelete {
    /// `Sql_cmd_delete::prepare_inner`
    fn prepare_inner(&mut self, r: &mut Resolver) -> Result<(), Reported> {
        let block = r.lex.current();
        r.setup_tables(block, self.multitable)?;
        r.lex.mark_used_columns = MarkColumns::Read;
        r.lex.want_privilege = session::auth_acls::SELECT_ACL;
        let mut deleted = Vec::new();
        for t in r.lex[block].table_list.clone() {
            if !r.lex[t].updating {
                continue;
            }
            let alias = r.lex[t].alias.clone();
            if !r.lex[t].updatable {
                let args = [(&alias[..]).into(), "DELETE".into()];
                return Err(r.thd.my_error(ER_NON_UPDATABLE_TABLE, &args));
            }
            // Of a view the table below it
            let mut leaf = t;
            while r.lex[leaf].is_view_or_derived() {
                if r.is_multiple_tables(leaf) {
                    let (db, name) = (r.lex[t].db.clone(), r.lex[t].table_name.clone());
                    return Err(r
                        .thd
                        .my_error(ER_VIEW_DELETE_MERGE_VIEW, &[(&db[..]).into(), (&name[..]).into()]));
                }
                leaf = r.lex[leaf].merge_underlying_list[0];
            }
            // `check_key_in_view`
            if leaf != t && r.lex[block].has_limit() && !r.has_key_in_view(t, leaf) {
                if r.thd.variables.updatable_views_with_limit == 0 {
                    let args = [(&alias[..]).into(), "DELETE".into()];
                    return Err(r.thd.my_error(ER_NON_UPDATABLE_TABLE, &args));
                }
                r.thd.push_warning(Severity::Note, ER_WARN_VIEW_WITHOUT_KEY, &[]);
            }
            if r.tables[leaf].file.table_flags(r.thd) & HA_DELETE_NOT_SUPPORTED != 0 {
                let name = r.lex[leaf].table_name.clone();
                return Err(r.thd.my_error(ER_ILLEGAL_HA, &[(&name[..]).into()]));
            }
            r.lex[leaf].deleted = true;
            r.lex[leaf].updating = true;
            deleted.push(leaf);
        }
        self.multitable |= r.should_switch_to_multi_table_if_subqueries(block);
        let nest = r.lex[block].table_nest.clone();
        let session = r.thd.variables.option_bits;
        if self.multitable {
            r.propagate_nullability(&nest, false);
            let added = SELECT_NO_JOIN_CACHE | SELECT_NO_UNLOCK;
            r.lex[block].make_active_options(session, added, OPTION_BUFFER_RESULT);
            r.lex[block].sj_candidates = Some(Vec::new());
        } else {
            r.lex[block].make_active_options(session, 0, 0);
        }
        r.lex.needs_row_ids = true;
        if r.lex[block].leaf_tables.len() >= 2 {
            let context = r.lex[block].context.expect("every block has one");
            r.setup_natural_join_row_types(&nest, context)?;
        }
        r.lex.allow_sum_func = 0;
        r.setup_conds(block)?;
        r.resolve_limits(block)?;
        if r.lex[block].is_ordered() {
            r.setup_base_ref_items(block);
            r.setup_order(block)?;
        }
        r.setup_ftfuncs(block)?;
        r.lex[block].exclude_from_table_unique_test = true;
        let all = r.lex.query_tables.clone();
        for t in deleted {
            if unique_table(r, t, &all, false).is_some() {
                return Err(update_non_unique_table_error(r, t));
            }
        }
        r.lex[block].exclude_from_table_unique_test = false;
        if r.lex[block].sj_candidates.take().is_some() {
            r.flatten_subqueries(block)?;
        }
        r.apply_local_transforms(block)?;
        for t in r.lex[block].leaf_tables.clone() {
            if r.lex[t].deleted {
                // The plan of several tables is chosen before it is known what the engine needs to delete a row.
                if !self.multitable {
                    set_up_table_for_delete(r, t);
                }
            }
        }
        let unit = r.lex.unit.expect("the statement has a query");
        r.lex[unit].prepared = true;
        Ok(())
    }

    fn plan(&mut self, r: &mut Resolver) -> Result<Option<ModificationPlan>, Reported> {
        r.lex.data_change = Some(Box::default());
        if self.multitable {
            let unit = r.lex.unit.expect("the statement has a query");
            r.optimize_expression(unit)?;
            for t in r.lex[r.lex.current()].leaf_tables.clone() {
                if r.lex[t].deleted {
                    set_up_table_for_delete(r, t);
                    r.tables[t].set_keyread(false);
                    mark_row_image(r.thd, &mut r.tables[t]);
                }
            }
            return Ok(None);
        }
        let leaves = &r.lex[r.lex.current()].leaf_tables;
        let table = leaves.iter().copied().find(|&t| r.lex[t].deleted);
        let table = table.expect("the statement names it");
        let row_by_row = has_triggers(&r.tables[table].share, EnumEventType::Delete) || logs_rows(r.thd);
        r.plan_modification(table, ModType::Delete, row_by_row).map(Some)
    }

    fn changed_tables(&self, r: &Resolver) -> Option<Vec<(TableId, bool)>> {
        let leaves = r.lex[r.lex.current()].leaf_tables.iter().copied();
        let deleted: Vec<TableId> = leaves.filter(|&t| r.lex[t].deleted).collect();
        let immediate = immediate_tables(r, &deleted);
        Some(deleted.into_iter().map(|t| (t, immediate.contains(&t))).collect())
    }

    fn execute_inner(&mut self, r: &mut Resolver, _: &mut Protocol) -> Result<(), Reported> {
        let Some(plan) = self.plan(r)? else {
            check_sql_safe_update(r)?;
            return delete_from_tables(r);
        };
        let table = plan.table;
        if plan.is_done {
            note_modified(r.thd, &r.tables[table], plan.examined_rows);
            r.thd.my_ok(plan.examined_rows, 0, b"");
            return Ok(());
        }
        let plan = SingleTablePlan::from(&plan);
        if r.lex.ignore {
            let _ = r.tables[table].file.extra(HaExtra::IgnoreDupKey);
        }
        mark_row_image(r.thd, &mut r.tables[table]);
        // Where the rows are sorted first, MySQL searches only after that, when the condition has been asked already: it holds for every row.
        // So the search is made for its errors alone.
        r.init_ftfuncs(r.lex.current())?;
        if plan.is_sorted {
            r.close_ftfuncs(r.lex.current());
        }
        let mut deleted_rows = 0;
        let done = for_each_row(r, table, &plan, plan.is_sorted, &mut |cx| {
            delete_current_row(cx, table, &mut deleted_rows)
        });
        note_modified(r.thd, &r.tables[table], deleted_rows);
        done?;
        r.thd.my_ok(deleted_rows, 0, b"");
        Ok(())
    }
}

/// `mark_modified_non_trans_table`
pub fn note_modified(thd: &mut Thd, table: &Table, rows: u64) {
    if rows > 0 && table.state.cached_table_flags & HA_NO_TRANSACTIONS != 0 {
        thd.cannot_safely_rollback_stmt = true;
    }
}

/// `DeleteCurrentRowAndProcessTriggers`
fn delete_current_row(cx: &mut EvalContext, table: TableId, deleted_rows: &mut u64) -> Result<(), Reported> {
    let table = &mut cx.tables[table];
    let event = EnumEventType::Delete;
    process_triggers(cx.thd, table, event, EnumActionTiming::Before, false)?;
    if check_all_child_fk_ref(cx.thd, table, FkDmlType::Delete).is_err() {
        // With IGNORE the row stays.
        return cx.thd.check_error();
    }
    let result = table.ha_delete_row(cx.thd, 0);
    if result.is_err() {
        return print_error(cx.thd, table, result);
    }
    *deleted_rows += 1;
    process_triggers(cx.thd, table, event, EnumActionTiming::After, false)
}

/// A table that rows are deleted from.
struct Target {
    table: TableId,
    /// The rows go while the query runs; otherwise after it, when their positions are known.
    immediate: bool,
    /// `Unique`: in the order of the positions.
    positions: BTreeSet<Vec<u8>>,
}

/// `DeleteRowsIterator`
struct DeleteRows {
    targets: Vec<Target>,
    deleted_rows: u64,
}

impl QueryResult for DeleteRows {
    fn send_result_set_metadata(&mut self, _: &mut Thd, _: &Items, _: &[ItemId], _: u32) -> Result<(), Reported> {
        Ok(())
    }
    /// `DoImmediateDeletesAndBufferRowIds`
    fn send_data(&mut self, cx: &mut EvalContext, _: &[ItemId]) -> Result<(), Reported> {
        for target in &mut self.targets {
            let table = &mut cx.tables[target.table];
            if table.null_row || table.status & (STATUS_DELETED | STATUS_NOT_FOUND) != 0 {
                continue;
            }
            if target.immediate {
                table.status |= STATUS_DELETED;
                let before = self.deleted_rows;
                let deleted = delete_current_row(cx, target.table, &mut self.deleted_rows);
                note_modified(cx.thd, &cx.tables[target.table], self.deleted_rows - before);
                deleted?;
            } else {
                table.position();
                if !target.positions.contains(&table.position) {
                    target.positions.insert(table.position.clone());
                }
            }
        }
        Ok(())
    }
    fn send_eof(&mut self, _: &mut Thd) -> Result<(), Reported> {
        Ok(())
    }
}

/// `GetImmediateDeleteTables`: the constant tables and the first of the others, unless one of them is read twice.
fn immediate_tables(r: &Resolver, targets: &[TableId]) -> Vec<TableId> {
    let all = &r.lex.query_tables;
    if targets.iter().any(|&t| unique_table(r, t, all, false).is_some()) {
        return Vec::new();
    }
    let block = r.lex.current();
    let Some(join) = &r.lex[block].join else {
        return Vec::new();
    };
    let candidates = join.best_ref.iter().take(join.const_tables + 1);
    candidates.map(|&tab| join.tabs[tab].table()).collect()
}

/// `SetUpTablesForDelete` for one table, but for the columns of the binary log: whole rows are read, and what the engine needs to delete them.
fn set_up_table_for_delete(r: &mut Resolver, t: TableId) {
    r.lex[t].covering_keys = 0;
    let table = &mut r.tables[t];
    table.prepare_for_position();
    table.mark_columns_needed_for_delete(false);
    mark_fields(table, EnumEventType::Delete);
}

/// `Sql_cmd_dml::execute_inner` with a `Query_result_delete`.
fn delete_from_tables(r: &mut Resolver) -> Result<(), Reported> {
    let block = r.lex.current();
    let leaves = r.lex[block].leaf_tables.iter().copied();
    let deleted: Vec<TableId> = leaves.filter(|&t| r.lex[t].deleted).collect();
    let immediate = immediate_tables(r, &deleted);
    let mut targets = Vec::new();
    for table in deleted {
        if r.lex.ignore {
            let _ = r.tables[table].file.extra(HaExtra::IgnoreDupKey);
        }
        targets.push(Target {
            table,
            immediate: immediate.contains(&table),
            positions: BTreeSet::new(),
        });
    }
    let mut rows = DeleteRows {
        targets,
        deleted_rows: 0,
    };
    let executor = Executor::new(r.lex);
    let mut done = executor.execute(r.thd, r.items, r.tables, &mut rows);
    let cx = &mut EvalContext {
        thd: r.thd,
        items: r.items,
        tables: r.tables,
        services: &executor,
    };
    // `DoDelayedDeletes`: after an error, too, where the rows deleted before cannot come back.
    let after_error = done.is_err() && cx.thd.cannot_safely_rollback_stmt && rows.deleted_rows > 0;
    if done.is_ok() || after_error {
        for target in &rows.targets {
            let positions: Vec<_> = target.positions.iter().cloned().collect();
            let before = rows.deleted_rows;
            let deleted = rows_at(cx, target.table, &positions, &mut |cx, _| {
                delete_current_row(cx, target.table, &mut rows.deleted_rows)
            });
            note_modified(cx.thd, &cx.tables[target.table], rows.deleted_rows - before);
            done = done.and(deleted);
            if done.is_err() {
                break;
            }
        }
        end_scans(cx.tables);
    }
    done?;
    cx.thd.my_ok(rows.deleted_rows, 0, b"");
    Ok(())
}
