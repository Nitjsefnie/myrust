// Copyright (c) 2004, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/sql_view.cc (open_and_read_view, parse_view_definition), sql/dd/dd_view.cc (read_view).

//! From the name of a view in a query to the query that it stands for.

use super::is_system_view_name;
use crate::thread_tables::open_tables;
use crate::value_generator::with_parse_mode;
use dd::{EnumCheckOption, EnumSecurityType, EnumViewAlgorithm, View};
use errors::ER_VIEW_FRM_NO_USER;
use item::TableId;
use parser::{PtSelectStmt, Statement, ViewCheck};
use query::{CONTEXT_ANALYSIS_ONLY_VIEW, ParseContext, Resolver, ViewAlgorithm, ViewRef, parse_sql, parser_options};
use session::charset::CollationId;
use session::{Reported, Severity, Thd};
use std::sync::Arc;

/// `open_and_read_view`, `parse_view_definition`: `table` names the view. The tables of the view stand behind it in the list of the
/// statement's tables afterwards, not opened.
pub fn open_view(r: &mut Resolver, table: TableId, view: &View) -> Result<(), Reported> {
    r.check_view_reference(table)?;
    let db = r.lex[table].db.clone();
    if view.definer_user.is_empty() && view.definer_host.is_empty() {
        let args = [(&db[..]).into(), (&view.name).into()];
        r.thd.push_warning(Severity::Warning, ER_VIEW_FRM_NO_USER, &args);
    }
    let names: Vec<Box<[u8]>> = (1..)
        .map_while(|i: u32| view.column_names.get_str(&i.to_string()))
        .map(|name| name.as_bytes().into())
        .collect();
    let reference = ViewRef {
        algorithm: match view.algorithm {
            EnumViewAlgorithm::Undefined => ViewAlgorithm::Undefined,
            EnumViewAlgorithm::TemporaryTable => ViewAlgorithm::Temptable,
            EnumViewAlgorithm::Merge => ViewAlgorithm::Merge,
        },
        with_check: match view.check_option {
            EnumCheckOption::None => ViewCheck::None,
            EnumCheckOption::Local => ViewCheck::Local,
            EnumCheckOption::Cascaded => ViewCheck::Cascaded,
        },
        updatable_view: view.is_updatable,
        suid: view.security_type != EnumSecurityType::Invoker,
        definer_user: view.definer_user.as_bytes().into(),
        definer_host: view.definer_host.as_bytes().into(),
        is_system_view: is_system_view_name(&String::from_utf8_lossy(&db), &view.name),
    };
    as_made(r, &db, view, |r| {
        let (text, select) = parse_view(r.thd, view)?;
        r.contextualize_view(table, reference, select, text.into())
    })?;
    // The tables of a view that is merged are locked as it is.
    let query = r.lex[table].derived.expect("just made");
    if r.lex.is_mergeable(query)
        && r.lex[table]
            .view
            .as_ref()
            .is_some_and(|v| v.algorithm != ViewAlgorithm::Temptable)
    {
        let (lock_type, action, mdl_type) = {
            let t = &r.lex[table];
            (t.lock_type, t.locked_row_action, t.mdl_type)
        };
        let first = r.lex[query].query_blocks[0];
        for below in r.lex[first].table_list.clone() {
            let t = &mut r.lex[below];
            (t.lock_type, t.locked_row_action, t.mdl_type) = (lock_type, action, mdl_type);
        }
    }
    // Merging it says whether it can be written to.
    (r.lex[table].updatable, r.lex[table].insertable) = (false, false);
    if !names.is_empty() {
        r.lex[table].derived_column_names = Some(names);
    }
    Ok(())
}

/// Runs `f` with the database of the view as the current one, and the character sets of the client that made it: its texts have them.
fn as_made<R>(r: &mut Resolver, db: &[u8], view: &View, f: impl FnOnce(&mut Resolver) -> R) -> R {
    let collation = |id: u64| u16::try_from(id).ok().map(CollationId).filter(|id| id.get().is_some());
    let current = r.thd.db().cloned();
    r.thd.set_db(Some(Arc::from(db)));
    let vars = &mut r.thd.variables;
    let saved = (vars.character_set_client, vars.collation_connection);
    vars.character_set_client = collation(view.client_collation_id).unwrap_or(saved.0);
    vars.collation_connection = collation(view.connection_collation_id).unwrap_or(saved.1);
    let result = f(r);
    let vars = &mut r.thd.variables;
    (vars.character_set_client, vars.collation_connection) = saved;
    r.thd.set_db(current);
    result
}

/// The query of the view with its names resolved, as a statement of its own.
pub fn resolve_view(r: &mut Resolver, view: &View) -> Result<(), Reported> {
    let block = as_made(r, view.schema_ref.as_bytes(), view, |r| {
        let (text, select) = parse_view(r.thd, view)?;
        r.lex.text = text.into();
        r.lex.parsing_system_view = is_system_view_name(&view.schema_ref, &view.name);
        let block = r.new_top_level_query()?;
        let mut pc = ParseContext::new(block);
        r.contextualize_query(&mut pc, select.qe)?;
        r.finalize_query_expression(&mut pc)?;
        Ok(block)
    })?;
    open_tables(r)?;
    r.lex.context_analysis_only |= CONTEXT_ANALYSIS_ONLY_VIEW;
    let unit = r.lex.unit.expect("a query was made");
    r.lex.current_query_block = Some(block);
    r.prepare_expression(unit, 0, 0)
}

/// The definition as a tree, with the text in which its positions count.
fn parse_view(thd: &mut Thd, view: &View) -> Result<(Box<[u8]>, PtSelectStmt), Reported> {
    let parsed = with_parse_mode(thd, |thd| {
        let options = parser_options(thd)?;
        // The conditions of the statement stay.
        let conditions = std::mem::take(&mut thd.da().conditions);
        let parsed = parse_sql(thd, &view.definition, &options);
        thd.da().conditions.splice(0..0, conditions);
        parsed
    });
    let (parsed, _) = parsed?;
    let text = parsed.cpp.text(&view.definition).into();
    match parsed.statement {
        Statement::Select(select) => Ok((text, *select)),
        _ => unreachable!("CREATE VIEW stores a query"),
    }
}
