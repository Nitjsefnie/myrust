// Copyright (c) 2004, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/sql_view.cc.

//! CREATE, ALTER and DROP VIEW, and the opening of a view in a query.

mod columns;
mod definition;
mod open;

pub use definition::{ViewText, fill_dd_view_definition};
pub use open::{open_view, resolve_view};

use crate::auth::precheck;
use crate::dd_sql_view::{Change, update_referencing_views_metadata};
use crate::lock::lock_table_names;
use crate::sp::append_definer;
use crate::sql_base::tdc_remove_table;
use crate::sql_table::end_statement;
use crate::statement_log;
use crate::table::{TableName, table_name};
use crate::thread_tables::{close_thread_tables, open_tables};
use ::auth::check_valid_definer;
use dd::bootstrapper::INFORMATION_SCHEMA_NAME;
use dd::utils::my_time_t_to_ull_datetime;
use dd::{AbstractTable, DictionaryClient, EnumTableType, Kind, View};
use errors::*;
use handler::TmpTableType;
use item::{ItemId, ItemKind, Items, OpenTables, Printer};
use parser::{CreateView, LexUser, TableIdent, ViewAlgorithm, ViewCheck, ViewCreateMode, ViewSuid};
use query::{
    CONTEXT_ANALYSIS_ONLY_VIEW, Lex, ParseContext, ParsingOptions, Resolver, TableRef, check_column_name, same_name,
};
use session::security_ctx::AuthId;
use session::{Reported, Severity, Sqlcom, Thd};
use std::sync::Arc;
use strings::my_charset_utf8mb3_general_ci as system_charset_info;

/// `SYNTHETIC_FIELD_NAME`
const SYNTHETIC_FIELD_NAME: &str = "Name_exp_";
/// `NAME_LEN`, `NAME_CHAR_LEN`
use crate::table::{NAME_CHAR_LEN, NAME_LEN};
/// `MAX_FIELDS`
const MAX_FIELDS: usize = 4096;

/// `is_system_view_name`: the server makes these itself.
pub fn is_system_view_name(db: &str, _name: &str) -> bool {
    db == INFORMATION_SCHEMA_NAME
}

/// What CREATE and ALTER VIEW say beside the query: `LEX::create_view_…`.
struct Clauses {
    mode: ViewCreateMode,
    algorithm: ViewAlgorithm,
    suid: ViewSuid,
    definer: Option<Box<LexUser>>,
    if_not_exists: bool,
    column_names: Vec<parser::LexString>,
    check: ViewCheck,
    query_block: parser::SymbolLocation,
}

/// A view of the server itself, from its statement.
pub fn create_system_view(thd: &mut Thd, text: &str) -> Result<(), Reported> {
    let options = query::parser_options(thd)?;
    let (parsed, _) = query::parse_sql(thd, text.as_bytes(), &options)?;
    let cpp = parsed.cpp.text(text.as_bytes()).to_vec();
    let created = match parsed.statement {
        parser::Statement::CreateView(stmt) => create_view(thd, &cpp, *stmt),
        _ => unreachable!("the server's own definitions are of views"),
    };
    crate::mdl::MdlContext::release_transactional_locks(thd);
    created
}

/// CREATE VIEW, ALTER VIEW: `mysql_create_view`. `text` is the statement, in which the positions of the tree count.
pub fn create_view(thd: &mut Thd, text: &[u8], stmt: CreateView) -> Result<(), Reported> {
    if stmt.is_json_duality_view || stmt.materialization {
        let what = if stmt.materialization {
            "a materialized view"
        } else {
            "a JSON duality view"
        };
        return Err(thd.my_error(ER_NOT_SUPPORTED_YET, &[what.into()]));
    }
    let view = table_name(thd, &stmt.table_ident)?;
    let (mut items, mut tables) = (Items::default(), OpenTables::default());
    let mut lex = Lex {
        text: text.into(),
        sql_command: Sqlcom::CreateView,
        parsing_system_view: is_system_view_name(&view.db, &view.table_name),
        parsing_options: ParsingOptions {
            allows_variable: false,
            allows_select_into: false,
            ..ParsingOptions::default()
        },
        ..Lex::default()
    };
    let mut r = Resolver {
        thd,
        items: &mut items,
        tables: &mut tables,
        lex: &mut lex,
    };
    let done = mysql_create_view(&mut r, &view, stmt);
    close_thread_tables(thd, &mut tables);
    end_statement(thd, done)
}

fn mysql_create_view(r: &mut Resolver, view: &TableName, stmt: CreateView) -> Result<(), Reported> {
    let query = stmt.query_expression;
    let mut stmt = Clauses {
        mode: stmt.mode,
        algorithm: stmt.algorithm,
        suid: stmt.suid,
        definer: stmt.definer,
        if_not_exists: stmt.if_not_exists,
        column_names: stmt.column_names,
        check: stmt.check,
        query_block: stmt.query_block,
    };
    // The view itself is the first table of the statement while the query is taken apart.
    let block = r.new_top_level_query()?;
    let own = item::TableId(r.lex.table_refs.len() as u32);
    r.lex.table_refs.push(TableRef {
        // A locking clause of the query passes over it, as over the others.
        lock_type: r.lex.yacc_locks.lock_type,
        ..TableRef::default()
    });
    r.lex[block].table_list.push(own);
    let mut pc = ParseContext::new(block);
    r.contextualize_query(&mut pc, query)?;
    r.finalize_query_expression(&mut pc)?;
    // `unlink_first_table`
    r.lex[block].table_list.retain(|&t| t != own);
    let first = r.lex[block].table_list.first().copied();
    let context = r.lex[block].context.expect("every block has one");
    let c = &mut r.lex[context];
    (c.table_list, c.first_name_resolution_table) = (first, first);
    precheck::create_view(r, view, stmt.mode != ViewCreateMode::CreateNew)?;

    lock_table_names(r.thd, std::slice::from_ref(view), false, false)?;
    open_tables(r)?;
    let Some(schema) = DictionaryClient::acquire_schema(r.thd, &view.db)? else {
        return Err(r.thd.my_error(ER_BAD_DB_ERROR, &[(&view.db).into()]));
    };
    let old = DictionaryClient::acquire_abstract_table(r.thd, &view.db, &view.table_name)?;
    if stmt.mode == ViewCreateMode::Alter {
        fill_defined_view_parts(r.thd, view, old.as_ref(), &mut stmt)?;
    }
    let definer = definer(r.thd, stmt.definer.as_deref());
    check_valid_definer(r.thd, &AuthId::new(definer.0.as_str(), definer.1.as_str()))?;

    for i in 0..r.lex.table_refs.len() {
        let t = &r.lex.table_refs[i];
        let is_itself = *t.db == *view.db.as_bytes() && *t.table_name == *view.table_name.as_bytes();
        if t.is_view && is_itself {
            let args = [(&view.db).into(), (&view.table_name).into()];
            return Err(r.thd.my_error(ER_NO_SUCH_TABLE, &args));
        }
        let table = r.tables.tables.get(i).and_then(Option::as_ref);
        if table.is_some_and(|table| table.share.tmp_table != TmpTableType::NoTmpTable) {
            let args = [(&t.alias[..]).into()];
            return Err(r.thd.my_error(ER_VIEW_SELECT_TMPTABLE, &args));
        }
    }

    r.lex.context_analysis_only |= CONTEXT_ANALYSIS_ONLY_VIEW;
    let unit = r.lex.unit.expect("a query was made");
    r.lex.current_query_block = Some(block);
    r.prepare_expression(unit, 0, 0)?;
    make_valid_column_names(r);
    let names = &stmt.column_names;
    let visible = visible_fields(r, block);
    check_duplicate_names(r, names, &visible)?;
    if r.lex[block].fields.len() > MAX_FIELDS {
        return Err(r.thd.my_error(ER_TOO_MANY_FIELDS, &[]));
    }

    precheck::check_view_columns(r, view)?;

    let text = text_for_log(r, view, &stmt, &definer);
    statement_log::set_text(r.thd, text);
    let use_existing_view = register_view(r, view, &schema, old, &stmt, definer)?;
    if use_existing_view {
        statement_log::is_not_atomic(r.thd);
        let args = [(&view.table_name).into()];
        r.thd.push_warning(Severity::Note, ER_TABLE_EXISTS_ERROR, &args);
        return Ok(());
    }
    tdc_remove_table(&view.db, &view.table_name);
    update_referencing_views_metadata(r.thd, view, None, Change::Update)
}

pub(crate) fn visible_fields(r: &Resolver, block: item::QueryBlockId) -> Vec<ItemId> {
    let fields = r.lex[block].fields.iter().copied();
    fields.filter(|&f| !r.items[f].base.hidden).collect()
}

/// The statement as the log has it: with what the client has left out
fn text_for_log(r: &mut Resolver, view: &TableName, stmt: &Clauses, definer: &(String, String)) -> Vec<u8> {
    let mut out = match stmt.mode {
        ViewCreateMode::CreateNew => b"CREATE ".to_vec(),
        ViewCreateMode::Alter => b"ALTER ".to_vec(),
        ViewCreateMode::CreateOrReplace => b"CREATE OR REPLACE ".to_vec(),
    };
    let query = r.lex.text[stmt.query_block.range()].trim_ascii();
    let mut p = Printer::new(r.items, r.thd, &mut out, 0);
    p.text(match stmt.algorithm {
        ViewAlgorithm::Undefined => "ALGORITHM=UNDEFINED ",
        ViewAlgorithm::Temptable => "ALGORITHM=TEMPTABLE ",
        ViewAlgorithm::Merge => "ALGORITHM=MERGE ",
    });
    append_definer(&mut p, (&definer.0, &definer.1));
    p.text(match stmt.suid {
        ViewSuid::Invoker => "SQL SECURITY INVOKER VIEW ",
        ViewSuid::Default | ViewSuid::Definer => "SQL SECURITY DEFINER VIEW ",
    });
    if stmt.mode == ViewCreateMode::CreateNew && stmt.if_not_exists {
        p.text("IF NOT EXISTS ");
    }
    if r.thd.db().is_none_or(|db| db[..] != *view.db.as_bytes()) {
        p.identifier(view.db.as_bytes());
        p.text(".");
    }
    p.identifier(view.table_name.as_bytes());
    for (i, name) in stmt.column_names.iter().enumerate() {
        p.text(if i > 0 { ", " } else { "(" });
        p.identifier(name);
    }
    p.text(if stmt.column_names.is_empty() { " AS " } else { ") AS " });
    p.out.extend_from_slice(query);
    out
}

/// `fill_defined_view_parts`: what ALTER VIEW does not say stays.
fn fill_defined_view_parts(
    thd: &mut Thd,
    name: &TableName,
    old: Option<&AbstractTable>,
    stmt: &mut Clauses,
) -> Result<(), Reported> {
    let args = [(&name.db).into(), (&name.table_name).into()];
    let old = match old {
        Some(AbstractTable::View(view)) => view,
        Some(AbstractTable::Table(_)) => {
            let args = [(&name.db).into(), (&name.table_name).into(), "VIEW".into()];
            return Err(thd.my_error(ER_WRONG_OBJECT, &args));
        }
        None => return Err(thd.my_error(ER_NO_SUCH_TABLE, &args)),
    };
    if stmt.definer.is_none() {
        stmt.definer = Some(Box::new(LexUser {
            user: Some(old.definer_user.as_bytes().into()),
            host: Some(old.definer_host.as_bytes().into()),
            ..LexUser::default()
        }));
    }
    if stmt.algorithm == ViewAlgorithm::Undefined {
        stmt.algorithm = match old.algorithm {
            dd::EnumViewAlgorithm::Undefined => ViewAlgorithm::Undefined,
            dd::EnumViewAlgorithm::TemporaryTable => ViewAlgorithm::Temptable,
            dd::EnumViewAlgorithm::Merge => ViewAlgorithm::Merge,
        };
    }
    if stmt.suid == ViewSuid::Default {
        stmt.suid = match old.security_type {
            dd::EnumSecurityType::Invoker => ViewSuid::Invoker,
            dd::EnumSecurityType::Default | dd::EnumSecurityType::Definer => ViewSuid::Definer,
        };
    }
    Ok(())
}

/// `create_default_definer`, `get_current_user`: the user and the host. That accounts exist, and who may name another one, is checked
/// with the accounts.
fn definer(thd: &Thd, given: Option<&LexUser>) -> (String, String) {
    let text = |name: &[u8]| String::from_utf8_lossy(name).into_owned();
    match given {
        Some(LexUser {
            user: Some(user), host, ..
        }) => (text(user), host.as_ref().map_or_else(|| "%".into(), |host| text(host))),
        _ => {
            let (user, host) = thd.default_definer();
            (text(user), text(host))
        }
    }
}

/// `make_valid_column_names`: a name that was made from an expression and cannot be one of a column.
fn make_valid_column_names(r: &mut Resolver) {
    let unit = r.lex.unit.expect("a query was made");
    let mut column_no = 0;
    for block in r.lex[unit].query_blocks.clone() {
        for item in visible_fields(r, block) {
            column_no += 1;
            let name = &mut r.items[item].base.item_name;
            if name.is_autogenerated && check_column_name(name.as_bytes()) {
                *name = item::ItemName {
                    name: Some(format!("{SYNTHETIC_FIELD_NAME}{column_no}").into_bytes().into()),
                    ..name.clone()
                };
            }
        }
    }
}

/// `check_duplicate_names`: names that were made from expressions give way.
fn check_duplicate_names(r: &mut Resolver, names: &[parser::LexString], fields: &[ItemId]) -> Result<(), Reported> {
    if !names.is_empty() {
        if names.len() != fields.len() {
            return Err(r.thd.my_error(ER_VIEW_WRONG_LIST, &[]));
        }
        let twice = |(i, name): &(usize, &parser::LexString)| names[i + 1..].iter().any(|n| same_name(n, name));
        return match names.iter().enumerate().find(twice) {
            Some((_, name)) => Err(r.thd.my_error(ER_DUP_FIELDNAME, &[name[..].into()])),
            None => Ok(()),
        };
    }
    for (i, &item) in fields.iter().enumerate() {
        if matches!(r.items[r.items.real_item(item)].kind, ItemKind::Field(_)) {
            r.items[item].base.item_name.is_autogenerated = false;
        }
        for &check in &fields[..i] {
            let (name, other) = (&r.items[item].base.item_name, &r.items[check].base.item_name);
            if !same_name(name.as_bytes(), other.as_bytes()) {
                continue;
            }
            if name.is_autogenerated {
                make_unique_view_field_name(r, item, &fields[..=i]);
            } else if other.is_autogenerated {
                make_unique_view_field_name(r, check, &fields[..=i]);
            } else {
                let name = name.as_bytes().to_vec();
                return Err(r.thd.my_error(ER_DUP_FIELDNAME, &[(&name).into()]));
            }
        }
    }
    Ok(())
}

fn make_unique_view_field_name(r: &mut Resolver, target: ItemId, fields: &[ItemId]) {
    let old = r.items[target].base.item_name.as_bytes().to_vec();
    for attempt in 0.. {
        let mut name = SYNTHETIC_FIELD_NAME.as_bytes().to_vec();
        if attempt > 0 {
            name.extend_from_slice(format!("{attempt}_").as_bytes());
        }
        name.extend_from_slice(&old);
        name.truncate(NAME_LEN - 1);
        let (length, _) = system_charset_info.well_formed_len(&name, NAME_CHAR_LEN);
        name.truncate(length);
        let is_other = |&&f: &&ItemId| f != target && same_name(r.items[f].base.item_name.as_bytes(), &name);
        if fields.iter().find(is_other).is_none() {
            r.items[target].base.item_name.name = Some(name.into());
            return;
        }
    }
}

/// `mysql_register_view`: `true` when IF NOT EXISTS leaves the view that is there.
fn register_view(
    r: &mut Resolver,
    name: &TableName,
    schema: &dd::Schema,
    old: Option<AbstractTable>,
    stmt: &Clauses,
    definer: (String, String),
) -> Result<bool, Reported> {
    let unit = r.lex.unit.expect("a query was made");
    let mut algorithm = stmt.algorithm;
    if algorithm == ViewAlgorithm::Merge && !r.lex.is_mergeable(unit) {
        r.thd.push_warning(Severity::Warning, ER_WARN_VIEW_MERGE, &[]);
        algorithm = ViewAlgorithm::Undefined;
    }
    let text = ViewText::print(r, unit, algorithm);
    let algorithm = match algorithm {
        ViewAlgorithm::Undefined => dd::EnumViewAlgorithm::Undefined,
        ViewAlgorithm::Temptable => dd::EnumViewAlgorithm::TemporaryTable,
        ViewAlgorithm::Merge => dd::EnumViewAlgorithm::Merge,
    };
    let is_updatable = is_updatable_view(r, name, algorithm);
    let mut use_existing_view = false;
    let old = match old {
        Some(_) if stmt.mode == ViewCreateMode::CreateNew => {
            use_existing_view = stmt.if_not_exists;
            if !use_existing_view {
                let args = [(&name.table_name).into()];
                return Err(r.thd.my_error(ER_TABLE_EXISTS_ERROR, &args));
            }
            None
        }
        Some(AbstractTable::View(view)) => Some(view),
        Some(AbstractTable::Table(_)) => {
            let args = [(&name.db).into(), (&name.table_name).into(), "VIEW".into()];
            return Err(r.thd.my_error(ER_WRONG_OBJECT, &args));
        }
        None => None,
    };
    if stmt.check != ViewCheck::None && !is_updatable {
        let args = [(&name.db).into(), (&name.table_name).into()];
        return Err(r.thd.my_error(ER_VIEW_NONUPD_CHECK, &args));
    }
    if use_existing_view {
        return Ok(true);
    }
    let now = my_time_t_to_ull_datetime(r.thd.start_time / 1_000_000);
    let is_system_view = is_system_view_name(&name.db, &name.table_name);
    let mut view = View {
        name: name.table_name.clone(),
        type_: if is_system_view {
            EnumTableType::SystemView
        } else {
            EnumTableType::UserView
        },
        definer_user: definer.0,
        definer_host: definer.1,
        is_updatable,
        algorithm,
        check_option: match stmt.check {
            ViewCheck::None => dd::EnumCheckOption::None,
            ViewCheck::Local => dd::EnumCheckOption::Local,
            ViewCheck::Cascaded => dd::EnumCheckOption::Cascaded,
        },
        security_type: match stmt.suid {
            ViewSuid::Default => dd::EnumSecurityType::Default,
            ViewSuid::Invoker => dd::EnumSecurityType::Invoker,
            ViewSuid::Definer => dd::EnumSecurityType::Definer,
        },
        created: now,
        schema_id: schema.id,
        schema_ref: schema.name.clone(),
        ..View::default()
    };
    if let Some(old) = &old {
        (view.id, view.created, view.hidden) = (old.id, old.created, old.hidden);
        view.options = old.options.clone();
    }
    view.last_altered = now;
    for (name, number) in stmt.column_names.iter().zip(1..) {
        view.column_names
            .set(&number.to_string(), String::from_utf8_lossy(name));
    }
    let client = r.thd.variables.character_set_client.get().expect("it cannot be NULL");
    let connection = r.thd.variables.collation_connection.get().expect("it cannot be NULL");
    // `resolve_charset` by the name of the set: its default collation.
    let client = strings::find_primary(client.csname.as_bytes()).unwrap_or(client);
    view.client_collation_id = client.number.into();
    view.connection_collation_id = connection.number.into();
    fill_dd_view_definition(r, &mut view, text)?;
    match old {
        Some(_) => DictionaryClient::update(r.thd, Arc::new(view)),
        None => {
            DictionaryClient::store(r.thd, Arc::new(view))?;
        }
    }
    Ok(false)
}

/// `is_updatable_view`
pub(crate) fn is_updatable_view(r: &Resolver, name: &TableName, algorithm: dd::EnumViewAlgorithm) -> bool {
    let unit = r.lex.unit.expect("a query was made");
    if !r.lex.is_mergeable(unit)
        || algorithm == dd::EnumViewAlgorithm::TemporaryTable
        || is_system_view_name(&name.db, &name.table_name)
    {
        return false;
    }
    let block = r.lex[unit].query_blocks[0];
    let tables = &r.lex[block].table_list;
    let not_updatable = |t: &TableRef| {
        let view = t.view.as_ref();
        t.is_view_or_derived() && view.is_none_or(|view| !view.updatable_view)
    };
    let mut is_updatable = tables.iter().any(|&t| !(r.lex[t].is_view && not_updatable(&r.lex[t])));
    is_updatable &= !tables.iter().any(|&t| r.lex.is_inner_table_of_outer_join(t));
    // A column of a table that can be changed.
    is_updatable &= visible_fields(r, block)
        .into_iter()
        .any(|item| query::field_for_view_update(r.items, item).is_some());
    if !is_updatable {
        return false;
    }
    // The only table of the view is read by a subquery of it, too.
    if let [only] = tables[..] {
        let t = &r.lex[only];
        let same = |&&o: &&item::TableId| o != only && r.lex[o].db == t.db && r.lex[o].table_name == t.table_name;
        return r.lex.query_tables.iter().find(same).is_none();
    }
    true
}

/// DROP VIEW: `mysql_drop_view`.
pub fn drop_view(thd: &mut Thd, if_exists: bool, tables: &[TableIdent]) -> Result<(), Reported> {
    let mut names: Vec<TableName> = Vec::with_capacity(tables.len());
    for ident in tables {
        let name = table_name(thd, ident)?;
        if names.iter().any(|n| n.is(&name.db, &name.table_name)) {
            return Err(thd.my_error(ER_NONUNIQ_TABLE, &[(&name.table_name).into()]));
        }
        names.push(name);
    }
    lock_table_names(thd, &names, false, false)?;
    let done = drop_views(thd, if_exists, &names);
    end_statement(thd, done)
}

fn drop_views(thd: &mut Thd, if_exists: bool, names: &[TableName]) -> Result<(), Reported> {
    let mut views = Vec::new();
    let mut missing = Vec::new();
    for name in names {
        match DictionaryClient::acquire_abstract_table(thd, &name.db, &name.table_name)? {
            Some(AbstractTable::View(view)) => views.push((name, view.id)),
            Some(AbstractTable::Table(_)) => {
                let args = [(&name.db).into(), (&name.table_name).into(), "VIEW".into()];
                if !if_exists {
                    return Err(thd.my_error(ER_WRONG_OBJECT, &args));
                }
                thd.push_warning(Severity::Note, ER_WRONG_OBJECT, &args);
            }
            None if if_exists => thd.push_warning(Severity::Note, ER_BAD_TABLE_ERROR, &[(&name.text()).into()]),
            None => missing.push(name.text()),
        }
    }
    if !missing.is_empty() {
        return Err(thd.my_error(ER_BAD_TABLE_ERROR, &[(&missing.join(",")).into()]));
    }
    if views.is_empty() {
        statement_log::did_nothing(thd);
    }
    for (name, id) in views {
        DictionaryClient::drop(thd, Kind::AbstractTable, id);
        update_referencing_views_metadata(thd, name, None, Change::Drop)?;
    }
    Ok(())
}
