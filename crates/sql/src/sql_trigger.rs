// Copyright (c) 2004, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4: sql/sql_trigger.cc, sql/trigger.cc, sql/trigger_chain.cc, sql/table_trigger_dispatcher.cc, sql/dd/dd_trigger.cc.

//! Triggers: in the dictionary they are a part of their table; a session parses those of a table when a statement first needs them.

use crate::lock::{lock_table_names, mdl_lock_schema};
use crate::lock_tables;
use crate::mdl::{MdlContext, MdlDuration, MdlRequest, MdlType, Namespace};
use crate::sp::{SubStatementState, append_definer, check_trust_function_creators, definer_of, invalid_part};
use crate::sp::{new_trigger, sp_compile};
use crate::sp_check::check_program;
use crate::sp_head::{CreationCtx, SpHead};
use crate::sp_rcontext::SpRcontext;
use crate::sql_base::find_temporary_table;
use crate::sql_data_change::update_generated_write_fields;
use crate::sql_parse::Command;
use crate::statement_log;
use crate::table::{TableName, check_and_convert_db_name, table_name};
use ::handler::{Table, TableShare};
use auth::{check_table_access, check_valid_definer, may_access_table};
use dd::{DictionaryClient, EnumActionTiming, EnumEventType, Trigger};
use errors::*;
use item::Printer;
use parser::{CreateTrigger, SpName, TableLock, TriggerEvent};
use session::auth_acls::TRIGGER_ACL;
use session::charset::CollationId;
use session::security_ctx::AuthId;
use session::{DiagnosticsArea, Reported, Severity, Slot, Thd};
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;
use strings::my_charset_utf8mb3_general_ci as system_charset_info;

/// The programs of the triggers of a table (`Table_trigger_dispatcher::m_trigger_map`), in the order in which they run.
type TableTriggers = Vec<(EnumEventType, EnumActionTiming, Rc<SpHead>)>;

/// Those that the session has parsed, by the number of the table's description (`table_map_id`), which a change of a trigger changes.
#[derive(Default)]
struct TriggerCache(HashMap<u64, Rc<TableTriggers>>);

impl Slot for TriggerCache {}

fn definitions(share: &TableShare) -> &[Trigger] {
    let table = share.dd_table.as_ref().and_then(|t| t.downcast_ref::<dd::Table>());
    table.map_or(&[], |table| &table.triggers)
}

/// `has_triggers`
pub fn has_triggers(share: &TableShare, event: EnumEventType) -> bool {
    definitions(share).iter().any(|trigger| trigger.event_type == event)
}

fn bit(event: EnumEventType) -> u8 {
    1 << event as u8
}

/// The bit of an event in `trg_event_map`.
pub const TRG_INSERT: u8 = 1 << EnumEventType::Insert as u8;
pub const TRG_UPDATE: u8 = 1 << EnumEventType::Update as u8;
pub const TRG_DELETE: u8 = 1 << EnumEventType::Delete as u8;

pub fn has_triggers_of(share: &TableShare, trg_event_map: u8) -> bool {
    definitions(share)
        .iter()
        .any(|trigger| bit(trigger.event_type) & trg_event_map != 0)
}

/// `add_tables_and_routines_for_triggers`: the programs that these events run.
pub fn triggers_of_events(thd: &mut Thd, share: &TableShare, trg_event_map: u8) -> Result<Vec<Rc<SpHead>>, Reported> {
    if !has_triggers_of(share, trg_event_map) {
        return Ok(Vec::new());
    }
    let triggers = table_triggers(thd, share)?;
    let wanted = triggers.iter().filter(|(event, ..)| bit(*event) & trg_event_map != 0);
    Ok(wanted.map(|(_, _, sp)| sp.clone()).collect())
}

/// `create_full_trigger_definition`: names stand in the quotes of the session's `sql_mode`.
fn full_definition(thd: &Thd, table: &str, trigger: &Trigger) -> Vec<u8> {
    let mut out = b"CREATE ".to_vec();
    let items = item::Items::default();
    let mut p = Printer::new(&items, thd, &mut out, 0);
    append_definer(&mut p, (&trigger.definer_user, &trigger.definer_host));
    p.text("TRIGGER ");
    p.identifier(trigger.name.as_bytes());
    p.text(match trigger.action_timing {
        EnumActionTiming::Before => " BEFORE ",
        EnumActionTiming::After => " AFTER ",
    });
    p.text(match trigger.event_type {
        EnumEventType::Insert => "INSERT ON ",
        EnumEventType::Update => "UPDATE ON ",
        EnumEventType::Delete => "DELETE ON ",
    });
    p.identifier(table.as_bytes());
    p.text(" FOR EACH ROW ");
    p.out.extend(&trigger.action_statement);
    out
}

fn creation_ctx(trigger: &Trigger) -> CreationCtx {
    let collation = |id: dd::ObjectId| CollationId(id as u16);
    CreationCtx {
        client: collation(trigger.client_collation_id),
        connection: collation(trigger.connection_collation_id),
        database: collation(trigger.schema_collation_id),
    }
}

/// `finalize_load`: parses the triggers of the table.
fn table_triggers(thd: &mut Thd, share: &TableShare) -> Result<Rc<TableTriggers>, Reported> {
    if let Some(known) = thd.slot::<TriggerCache>().0.get(&share.table_map_id) {
        return Ok(known.clone());
    }
    let mut list = Vec::new();
    for trigger in definitions(share) {
        // It is parsed in the trigger's mode.
        let caller_mode = std::mem::replace(&mut thd.variables.sql_mode, trigger.sql_mode);
        let source = full_definition(thd, &share.table_name, trigger);
        thd.variables.sql_mode = caller_mode;
        let definer = (trigger.definer_user.clone(), trigger.definer_host.clone());
        let ctx = creation_ctx(trigger);
        thd.push_diagnostics_area(DiagnosticsArea::default());
        let sp = sp_compile(thd, &share.db, &source, trigger.sql_mode, ctx, definer);
        let da = thd.pop_diagnostics_area();
        let Ok(sp) = sp else {
            // `check_for_broken_triggers`
            let why = da.error().map_or(&b""[..], |error| &error.message_text);
            let args = [(&trigger.name).into(), why.into()];
            let text = session::message(ER_ERROR_IN_TRIGGER_BODY, thd.message_language, &args);
            return Err(thd.my_message(ER_PARSE_ERROR, text));
        };
        list.push((trigger.event_type, trigger.action_timing, Rc::new(sp)));
    }
    let list = Rc::new(list);
    let cache = &mut thd.slot::<TriggerCache>().0;
    if cache.len() > 256 {
        cache.clear();
    }
    cache.insert(share.table_map_id, list.clone());
    Ok(list)
}

/// `process_triggers`: runs the triggers of the event before or after a row of the table is changed. The row after the change is
/// `record[0]` and the one before it `record[1]`, or with `old_row_is_record1` false the other way round, as DELETE has it.
pub fn process_triggers(
    thd: &mut Thd,
    table: &mut Table,
    event: EnumEventType,
    timing: EnumActionTiming,
    old_row_is_record1: bool,
) -> Result<(), Reported> {
    let is_wanted = |t: &Trigger| (t.event_type, t.action_timing) == (event, timing);
    if !definitions(&table.share).iter().any(is_wanted) {
        return Ok(());
    }
    let triggers = table_triggers(thd, &table.share)?;
    let mut sets_columns = false;
    for (_, _, sp) in triggers.iter().filter(|(e, t, _)| (*e, *t) == (event, timing)) {
        let [first, second] = std::mem::take(&mut table.record);
        let rows = if old_row_is_record1 {
            [first, second]
        } else {
            [second, first]
        };
        let state = SubStatementState::reset(thd, true);
        let ((_, rows), columns_set, done) = sp.execute_trigger(thd, (table.share.clone(), RefCell::new(rows)));
        state.restore(thd);
        let [new, old] = rows.into_inner();
        table.record = if old_row_is_record1 { [new, old] } else { [old, new] };
        sets_columns |= !columns_set.is_empty();
        if let Some(given) = &mut table.fields_set_during_insert {
            columns_set.iter().for_each(|&column| given.set(column.into()));
        }
        done?;
    }
    // `has_updated_trigger_fields`: generated columns follow the columns that they are made of.
    if sets_columns && timing == EnumActionTiming::Before && event != EnumEventType::Delete {
        update_generated_write_fields(thd, table, None)?;
    }
    Ok(())
}

/// `enable_fields_temporary_nullability`: while values are set and BEFORE triggers run, a NOT NULL column may be NULL.
pub fn enable_fields_temporary_nullability(table: &mut Table) {
    for field in table.share.fields.iter().filter(|f| !f.is_nullable()) {
        field.set_tmp_nullable(&mut table.record[0]);
        field.set_notnull(&mut table.record[0]);
    }
}

/// `disable_fields_temporary_nullability`, `check_record` (for a new row `check_inserting_record`), `reset_field_nulls`: a NULL that
/// is left is an error now.
pub fn check_field_nulls(thd: &mut Thd, table: &mut Table, is_insert: bool) -> Result<(), Reported> {
    let share = table.share.clone();
    let not_null = || share.fields.iter().filter(|f| !f.is_nullable());
    for field in not_null() {
        let given = table.fields_set_during_insert.as_ref().filter(|_| is_insert);
        if given.is_none_or(|set| set.is_set(field.field_index.into())) && thd.check_error().is_ok() {
            let _ = field.check_constraints(thd, &mut table.record[0], ER_BAD_NULL_ERROR);
        }
    }
    for field in not_null() {
        field.set_notnull(&mut table.record[0]);
        field.reset_tmp_nullable(&mut table.record[0]);
    }
    thd.check_error()
}

/// `mark_fields`: a trigger may read and change every column.
/// shortcut: all columns are read and written, port mark_used_trigger_fields for engines that read only what is asked for.
pub fn mark_fields(table: &mut Table, event: EnumEventType) {
    if has_triggers(&table.share, event) {
        table.use_all_columns();
    }
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

fn database_of(thd: &mut Thd, name: &SpName) -> Result<String, Reported> {
    let db = match (&name.db, thd.db()) {
        (Some(db), _) => db.to_vec(),
        (None, Some(db)) => db.to_vec(),
        (None, None) => return Err(thd.my_error(ER_NO_DB_ERROR, &[])),
    };
    check_and_convert_db_name(thd, &db)
}

/// `acquire_exclusive_mdl_for_trigger`
fn lock_trigger(thd: &mut Thd, db: &str, name: &str) -> Result<(), Reported> {
    let mut name = name.as_bytes().to_vec();
    system_charset_info.casedn_str(&mut name);
    let (x, transaction) = (MdlType::Exclusive, MdlDuration::Transaction);
    let request = MdlRequest::new(Namespace::Trigger, db, &text(&name), x, transaction);
    MdlContext::acquire_lock(thd, &request)
}

fn same_name(a: &str, b: &[u8]) -> bool {
    system_charset_info.strnncoll(a.as_bytes(), b, false) == 0
}

/// Under LOCK TABLES the table has to be locked for writing; it is opened again after the change.
fn with_closed_table<T>(
    thd: &mut Thd,
    change: impl FnOnce(&mut Thd, &mut Vec<TableLock>) -> Result<T, Reported>,
) -> Result<T, Reported> {
    let mut closed = Vec::new();
    let done = change(thd, &mut closed);
    lock_tables::reopen(thd, closed, &[]);
    done
}

pub fn create_trigger(thd: &mut Thd, raw: &[u8], cpp: Arc<[u8]>, tree: CreateTrigger) -> Result<(), Reported> {
    with_closed_table(thd, |thd, closed| create(thd, raw, cpp, tree, closed))
}

pub fn drop_trigger(thd: &mut Thd, if_exists: bool, name: &SpName) -> Result<(), Reported> {
    with_closed_table(thd, |thd, closed| drop(thd, if_exists, name, closed))
}

/// `Sql_cmd_create_trigger::execute`, `Table_trigger_dispatcher::create_trigger`
fn create(
    thd: &mut Thd,
    raw: &[u8],
    cpp: Arc<[u8]>,
    create: CreateTrigger,
    closed: &mut Vec<TableLock>,
) -> Result<(), Reported> {
    let db = database_of(thd, &create.name)?;
    // `LEX::copy_db_to`: a table without a database is of that of the trigger.
    let mut table = create.table_ident.clone();
    table.db.get_or_insert_with(|| db.as_str().into());
    let table = table_name(thd, &table)?;
    let name = text(&create.name.name);
    if same_name("mysql", table.db.as_bytes()) {
        return Err(thd.my_error(ER_NO_TRIGGERS_ON_SYSTEM_SCHEMA, &[]));
    }
    check_trust_function_creators(thd)?;
    if find_temporary_table(thd, &table.db, &table.table_name).is_some() {
        return Err(thd.my_error(ER_TRG_ON_VIEW_OR_TEMP_TABLE, &[(&table.table_name).into()]));
    }
    check_table_access(
        thd,
        TRIGGER_ACL,
        table.db.as_bytes(),
        table.table_name.as_bytes(),
        false,
    )?;
    let definer = definer_of(thd, create.definer.as_deref());
    check_valid_definer(thd, &AuthId::new(definer.0.as_str(), definer.1.as_str()))?;
    let (begin, end) = (create.definition_begin, create.body.definition_end);
    statement_log::set_definition(thd, (&definer.0, &definer.1), &cpp, begin, end);
    mdl_lock_schema(thd, &table.db, MdlDuration::Transaction)?;
    let share = subject_table(thd, &table)?;
    *closed = lock_tables::close_for_ddl(thd, vec![table.clone()])?;
    lock_table_names(thd, std::slice::from_ref(&table), true, false)?;
    lock_trigger(thd, &db, &name)?;
    if !table.db.eq_ignore_ascii_case(&db) {
        return Err(thd.my_error(ER_TRG_IN_WRONG_SCHEMA, &[]));
    }
    let Some(schema) = DictionaryClient::acquire_schema(thd, &db)? else {
        return Err(thd.my_error(ER_BAD_DB_ERROR, &[(&db).into()]));
    };
    if let Some(of) = DictionaryClient::get_table_name_by_trigger_name(thd, schema.id, &name)? {
        if !create.if_not_exists {
            return Err(thd.my_error(ER_TRG_ALREADY_EXISTS, &[]));
        }
        if !same_name(&of, table.table_name.as_bytes()) {
            let args = [(&table.db).into(), (&name).into()];
            return Err(thd.my_error(ER_IF_NOT_EXISTS_UNSUPPORTED_TRG_EXISTS_ON_DIFFERENT_TABLE, &args));
        }
        let args = [(&name).into(), (&table.db).into(), (&of).into()];
        thd.push_warning(Severity::Note, ER_WARN_TRG_ALREADY_EXISTS, &args);
        statement_log::is_not_atomic(thd);
        thd.my_ok(0, 0, b"");
        return Ok(());
    }
    let (body, body_utf8) = (create.body.body.clone(), create.body.body_utf8.clone());
    let ctx = CreationCtx::of(thd);
    let sp = new_trigger(
        thd,
        &db,
        &name,
        create.body,
        (Arc::from(raw), cpp),
        ctx,
        definer.clone(),
        !create.is_before || create.event == TriggerEvent::Delete,
    )?;
    // The names of columns are looked for in the table.
    let empty = [share.new_record(), share.new_record()];
    let rctx = SpRcontext::new(thd, &sp, Some((share.clone(), RefCell::new(empty))));
    let saved = rctx.enter(thd);
    let checked = check_program(thd, &sp);
    thd.sp_runtime_ctx = saved;
    checked?;
    if let Some(wrong) = invalid_part(&body_utf8) {
        let csname = system_charset_info.csname;
        let args = [
            "trigger".into(),
            (&db).into(),
            (&name).into(),
            csname.into(),
            (&wrong[..]).into(),
        ];
        return Err(thd.my_error(ER_DEFINITION_CONTAINS_INVALID_STRING, &args));
    }
    let Some(old) = DictionaryClient::acquire_table(thd, &table.db, &table.table_name)? else {
        let args = [(&table.db).into(), (&table.table_name).into()];
        return Err(thd.my_error(ER_NO_SUCH_TABLE, &args));
    };
    let database = dd::dd_schema::get_default_db_collation(thd, &schema)?;
    // Microseconds, of which two digits behind the point are kept.
    let now = thd.query_start_timeval_trunc(2);
    let now = now.tv_sec as u64 * 1_000_000 + now.tv_usec as u64;
    let trigger = Trigger {
        name,
        event_type: match create.event {
            TriggerEvent::Insert => EnumEventType::Insert,
            TriggerEvent::Update => EnumEventType::Update,
            TriggerEvent::Delete => EnumEventType::Delete,
        },
        action_timing: match create.is_before {
            true => EnumActionTiming::Before,
            false => EnumActionTiming::After,
        },
        action_statement: body.into(),
        action_statement_utf8: text(&body_utf8),
        created: now,
        last_altered: now,
        sql_mode: thd.variables.sql_mode,
        definer_user: definer.0,
        definer_host: definer.1,
        client_collation_id: ctx.client.0.into(),
        connection_collation_id: ctx.connection.0.into(),
        schema_collation_id: database.number.into(),
        ..Trigger::default()
    };
    let mut new = (*old).clone();
    add_trigger(
        thd,
        &mut new.triggers,
        trigger,
        create.ordering.as_ref().map(|(f, n)| (*f, &n[..])),
    )?;
    DictionaryClient::update(thd, Arc::new(new));
    DictionaryClient::commit_modified_objects(thd)?;
    thd.my_ok(0, 0, b"");
    Ok(())
}

/// `open_and_lock_subj_table`: the description of the table.
fn subject_table(thd: &mut Thd, table: &TableName) -> Result<Arc<TableShare>, Reported> {
    use crate::sql_base::{OpenedTable, close_table, open_table};
    match open_table(thd, table, MdlType::SharedNoWrite)? {
        OpenedTable::Table(open) => {
            let share = open.share.clone();
            close_table(thd, open);
            Ok(share)
        }
        OpenedTable::View(_) => {
            let args = [(&table.db).into(), (&table.table_name).into(), "BASE TABLE".into()];
            Err(thd.my_error(ER_WRONG_OBJECT, &args))
        }
    }
}

/// `add_trigger`, `add_trigger_following`, `add_trigger_preceding`: into the list of all triggers, those of one event and timing
/// numbered from 1 (`action_order`).
fn add_trigger(
    thd: &mut Thd,
    list: &mut Vec<Trigger>,
    trigger: Trigger,
    ordering: Option<(bool, &[u8])>,
) -> Result<(), Reported> {
    let kind = |t: &Trigger| (t.event_type, t.action_timing);
    let of = kind(&trigger);
    let place = match ordering {
        None => list
            .iter()
            .rposition(|t| kind(t) == of)
            .map_or(list.len(), |last| last + 1),
        Some((follows, anchor)) => {
            let found = list.iter().position(|t| kind(t) == of && same_name(&t.name, anchor));
            let Some(found) = found else {
                return Err(thd.my_error(ER_REFERENCED_TRG_DOES_NOT_EXIST, &[anchor.into()]));
            };
            found + follows as usize
        }
    };
    list.insert(place, trigger);
    number_triggers(list);
    Ok(())
}

fn number_triggers(list: &mut [Trigger]) {
    for i in 0..list.len() {
        let kind = (list[i].event_type, list[i].action_timing);
        let before = list[..i].iter().filter(|t| (t.event_type, t.action_timing) == kind);
        list[i].action_order = before.count() as u32 + 1;
    }
}

/// The database and the table of a trigger, if it is there
pub(crate) fn table_of_trigger(thd: &mut Thd, name: &SpName) -> Result<Option<(String, String)>, Reported> {
    let db = database_of(thd, name)?;
    let Some(schema) = DictionaryClient::acquire_schema(thd, &db)? else {
        return Ok(None);
    };
    let table = DictionaryClient::get_table_name_by_trigger_name(thd, schema.id, &text(&name.name))?;
    Ok(table.map(|table| (db, table)))
}

/// `get_table_for_trigger`. `None`: there is no such trigger, which IF EXISTS allows.
fn table_for_trigger(thd: &mut Thd, db: &str, name: &str, if_exists: bool) -> Result<Option<String>, Reported> {
    let (code, of) = match DictionaryClient::acquire_schema(thd, db)? {
        None => (ER_BAD_DB_ERROR, None),
        Some(schema) => {
            let of = DictionaryClient::get_table_name_by_trigger_name(thd, schema.id, name)?;
            (ER_TRG_DOES_NOT_EXIST, of)
        }
    };
    if of.is_none() {
        statement_log::did_nothing(thd);
        let args = [db.into()];
        let args = if code == ER_BAD_DB_ERROR { &args[..] } else { &[] };
        if !if_exists {
            return Err(thd.my_error(code, args));
        }
        thd.push_warning(Severity::Note, code, args);
    }
    Ok(of)
}

/// `Sql_cmd_drop_trigger::execute`
fn drop(thd: &mut Thd, if_exists: bool, name: &SpName, closed: &mut Vec<TableLock>) -> Result<(), Reported> {
    let db = database_of(thd, name)?;
    let name = text(&name.name);
    mdl_lock_schema(thd, &db, MdlDuration::Transaction)?;
    lock_trigger(thd, &db, &name)?;
    let Some(table_name) = table_for_trigger(thd, &db, &name, if_exists)? else {
        thd.my_ok(0, 0, b"");
        return Ok(());
    };
    let table = TableName { db, table_name };
    check_table_access(
        thd,
        TRIGGER_ACL,
        table.db.as_bytes(),
        table.table_name.as_bytes(),
        false,
    )?;
    *closed = lock_tables::close_for_ddl(thd, vec![table.clone()])?;
    lock_table_names(thd, std::slice::from_ref(&table), true, false)?;
    let Some(old) = DictionaryClient::acquire_table(thd, &table.db, &table.table_name)? else {
        return Err(thd.my_error(ER_TRG_DOES_NOT_EXIST, &[]));
    };
    let mut new = (*old).clone();
    new.triggers.retain(|t| !same_name(&t.name, name.as_bytes()));
    number_triggers(&mut new.triggers);
    DictionaryClient::update(thd, Arc::new(new));
    DictionaryClient::commit_modified_objects(thd)?;
    thd.my_ok(0, 0, b"");
    Ok(())
}

/// `show_create_trigger`
pub fn show_create_trigger(command: Command, name: &SpName) -> Result<(), Reported> {
    let Command { thd, protocol, .. } = command;
    let db = database_of(thd, name)?;
    let name = text(&name.name);
    let table = match table_for_trigger(thd, &db, &name, false)? {
        Some(of) => DictionaryClient::acquire_table(thd, &db, &of)?,
        None => None,
    };
    let trigger = table.as_ref().and_then(|table| {
        let of_name = table.triggers.iter().find(|t| same_name(&t.name, name.as_bytes()));
        of_name.map(|trigger| (table.name.clone(), trigger.clone()))
    });
    let Some((table, trigger)) = trigger else {
        return Err(thd.my_error(ER_TRG_DOES_NOT_EXIST, &[]));
    };
    if may_access_table(thd, TRIGGER_ACL, db.as_bytes(), table.as_bytes(), false).is_none() {
        return Err(thd.my_error(ER_SPECIFIC_ACCESS_DENIED_ERROR, &["TRIGGER".into()]));
    }
    let source = full_definition(thd, &table, &trigger);
    let client = CollationId(trigger.client_collation_id as u16).get();
    crate::sql_show_program::show_create(
        thd,
        protocol,
        ("Trigger", "SQL Original Statement"),
        trigger.name.as_bytes(),
        trigger.sql_mode,
        (Some(&source), client),
        Some([
            trigger.client_collation_id,
            trigger.connection_collation_id,
            trigger.schema_collation_id,
        ]),
        Some(trigger.created),
    )
}

#[test]
fn a_trigger_is_quoted_as_the_session_has_it() {
    let trigger = Trigger {
        name: "tr".into(),
        action_statement: b"SET @a = 1".to_vec(),
        ..Trigger::default()
    };
    let mut thd = Thd::new(1);
    let text = |thd: &Thd| String::from_utf8(full_definition(thd, "t", &trigger)).unwrap();
    assert!(text(&thd).contains(" TRIGGER `tr` "));
    thd.variables.sql_mode |= session::MODE_ANSI_QUOTES;
    assert!(text(&thd).contains(" TRIGGER \"tr\" "));
}
