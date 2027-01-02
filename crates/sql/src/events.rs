// Copyright (c) 2004, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4: sql/events.cc, sql/event_parse_data.cc, sql/event_db_repository.cc, sql/dd/dd_event.cc.

//! CREATE, ALTER and DROP EVENT, SHOW CREATE EVENT, and the start of the event scheduler with the server.

use crate::event_queue::{EVENT_QUEUE, EventQueueElement};
use crate::event_scheduler::SCHEDULER;
use crate::mdl::{MdlContext, MdlDuration, MdlRequest, MdlType, Namespace};
use crate::sp::{append_definer, append_unescaped, definer_of, invalid_part};
use crate::sp_check::check_program;
use crate::sp_head::{CreationCtx, SpHead};
use crate::sql_parse::Command;
use crate::sql_show_program::{ShownColumn, show_row};
use crate::statement_log;
use crate::table::check_and_convert_db_name;
use crate::transaction;
use auth::{CheckDb, check_access, check_valid_definer};
use binlog::session_log::{self, DdlEvent};
use dd::{DictionaryClient, EnumEventStatus, EnumIntervalField, EnumOnCompletion, Event, Kind, Schema};
use errors::*;
use item::item_timefunc::{INTERVAL_NAMES, get_interval_value};
use item::{EvalContext, ItemId, Items, OpenTables, Printer};
use mysys::my_time::{IntervalType, TIME_NO_ZERO_DATE};
use mysys::tztime::TimeZone;
use parser::{EnumSpType, EventSchedule, EventStatement, EventStatus, Expr, SpCode, SpName};
use query::{Lex, ParseContext, Resolver};
use session::auth_acls::EVENT_ACL;
use session::charset::CollationId;
use session::security_ctx::AuthId;
use session::set_var::{SetVar, VarType};
use session::{GLOBAL, Reported, SQL_MODE_NAMES, Severity, Sqlcom, Thd, next_query_id};
use std::sync::Arc;
use strings::{SqlString, my_charset_utf8mb3_general_ci as system_charset_info};

/// `EVEX_MAX_INTERVAL_VALUE`
const EVEX_MAX_INTERVAL_VALUE: u64 = 1_000_000_000;

/// The values of `event_scheduler`.
pub const EVENTS_OFF: u64 = 0;
pub const EVENTS_ON: u64 = 1;
pub const EVENTS_DISABLED: u64 = 2;

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// `query_start_in_secs`
pub fn query_start_in_secs(thd: &Thd) -> i64 {
    (thd.start_time / 1_000_000) as i64
}

fn check_event_access(thd: &mut Thd, db: &str) -> Result<(), Reported> {
    check_access(thd, EVENT_ACL, CheckDb::Name(db.as_bytes()), false).map(|_| ())
}

fn database_of(thd: &mut Thd, name: &SpName) -> Result<String, Reported> {
    let db = match (&name.db, thd.db()) {
        (Some(db), _) => db.to_vec(),
        (None, Some(db)) => db.to_vec(),
        (None, None) => return Err(thd.my_error(ER_NO_DB_ERROR, &[])),
    };
    check_and_convert_db_name(thd, &db)
}

/// `dd::Event::create_mdl_key`: events are found without regard to case.
fn event_lock(db: &str, name: &str, type_: MdlType, duration: MdlDuration) -> MdlRequest {
    let mut name = name.as_bytes().to_vec();
    system_charset_info.casedn_str(&mut name);
    MdlRequest::new(Namespace::Event, db, &text(&name), type_, duration)
}

/// `lock_object_name` for an event.
pub fn lock_event(thd: &mut Thd, db: &str, name: &str) -> Result<(), Reported> {
    if crate::lock_tables::is_under_lock_tables(thd) {
        return Err(thd.my_error(ER_LOCK_OR_ACTIVE_TRANSACTION, &[]));
    }
    crate::lock::mdl_lock_schema(thd, db, MdlDuration::Transaction)?;
    let request = event_lock(db, name, MdlType::Exclusive, MdlDuration::Transaction);
    MdlContext::acquire_lock(thd, &request)
}

/// The event, with a lock that keeps others from changing it while it is read.
pub fn load_named_event(thd: &mut Thd, db: &str, name: &str) -> Result<Arc<Event>, Reported> {
    crate::lock::mdl_lock_schema(thd, db, MdlDuration::Transaction)?;
    let request = event_lock(db, name, MdlType::SharedHighPrio, MdlDuration::Transaction);
    MdlContext::acquire_lock(thd, &request)?;
    match DictionaryClient::acquire_event(thd, db, name)? {
        Some(event) => Ok(event),
        None => Err(thd.my_error(ER_EVENT_DOES_NOT_EXIST, &[name.into()])),
    }
}

/// `Event_parse_data`, its expressions evaluated.
struct EventParseData {
    /// `None`: ALTER EVENT without ON COMPLETION.
    on_completion: Option<EnumOnCompletion>,
    status: EventStatus,
    status_changed: bool,
    do_not_create: bool,
    starts: Option<i64>,
    ends: Option<i64>,
    execute_at: Option<i64>,
    /// `expression`, `interval`
    interval: Option<(u32, IntervalType)>,
}

/// Resolves an expression of the schedule and gives it to `use_it` (`ResolveScalarItem`).
fn with_item<R>(
    thd: &mut Thd,
    text: &Arc<[u8]>,
    expr: &Expr,
    use_it: impl FnOnce(&mut EvalContext, ItemId) -> Result<R, Reported>,
) -> Result<R, Reported> {
    let mut lex = Lex {
        text: text.clone(),
        sql_command: Sqlcom::CreateEvent,
        ..Lex::default()
    };
    let mut r = Resolver {
        thd,
        items: &mut Items::default(),
        tables: &mut OpenTables::default(),
        lex: &mut lex,
    };
    let block = r.new_top_level_query()?;
    let mut item = r.itemize(&mut ParseContext::new(block), expr.clone())?;
    // `check_event_schedule_expression`
    if r.lex.table_or_sp_used() {
        let what = "Event schedule expressions which contain subqueries or stored function calls";
        return Err(r.thd.my_error(ER_NOT_SUPPORTED_YET, &[what.into()]));
    }
    r.fix_fields(&mut item)?;
    r.check_cols(item, 1)?;
    r.optimize_lone_subqueries(block)?;
    r.eval(|cx| use_it(cx, item))
}

/// `report_bad_value`
fn report_bad_value(cx: &mut EvalContext, what: &str, item: ItemId) -> Reported {
    if let Err(reported) = cx.thd.check_error() {
        return reported;
    }
    let mut value = SqlString::default();
    match cx.val_str(item, &mut value) {
        Ok(Some(())) => cx.thd.my_error(ER_WRONG_VALUE, &[what.into(), value.as_bytes().into()]),
        Ok(None) => cx.thd.my_error(ER_WRONG_VALUE, &[what.into(), "NULL".into()]),
        Err(reported) => reported,
    }
}

/// The time that an expression gives, in seconds since 1970; `None`: it is none.
fn time_of(cx: &mut EvalContext, item: ItemId) -> Result<Option<i64>, Reported> {
    let Some(time) = cx.val_datetime(item, TIME_NO_ZERO_DATE)? else {
        return Ok(None);
    };
    let (seconds, _) = cx.thd.time_zone().TIME_to_gmt_sec(&time);
    Ok((seconds != 0).then_some(seconds))
}

impl EventParseData {
    /// `resolve`
    fn new(thd: &mut Thd, text: &Arc<[u8]>, tree: &EventStatement) -> Result<EventParseData, Reported> {
        let mut data = EventParseData {
            on_completion: match tree.on_completion_preserve {
                Some(true) => Some(EnumOnCompletion::Preserve),
                Some(false) => Some(EnumOnCompletion::Drop),
                None => (!tree.is_alter).then_some(EnumOnCompletion::Drop),
            },
            status: tree.status.unwrap_or(EventStatus::Enabled),
            status_changed: tree.status.is_some(),
            do_not_create: false,
            starts: None,
            ends: None,
            execute_at: None,
            interval: None,
        };
        match tree.schedule.as_deref() {
            None => {}
            Some(EventSchedule::At(at)) => {
                let time = with_item(thd, text, at, |cx, item| match time_of(cx, item)? {
                    Some(time) => Ok(time),
                    None => Err(report_bad_value(cx, "AT", item)),
                })?;
                if !data.check_if_in_the_past(thd, tree.is_alter, time)? {
                    data.execute_at = Some(time);
                }
            }
            Some(EventSchedule::Every {
                expression,
                interval,
                starts,
                ends,
            }) => {
                data.interval = Some((init_interval(thd, text, expression, *interval)?, *interval));
                data.starts = match starts {
                    Some(starts) => Some(with_item(thd, text, starts, |cx, item| match time_of(cx, item)? {
                        Some(time) => Ok(time),
                        None => Err(report_bad_value(cx, "STARTS", item)),
                    })?),
                    None => Some(query_start_in_secs(thd)),
                };
                if let Some(ends) = ends {
                    let time = with_item(thd, text, ends, time_of)?;
                    let time = time.filter(|&time| data.starts.is_none_or(|starts| starts < time));
                    let Some(time) = time else {
                        return Err(thd.my_error(ER_EVENT_ENDS_BEFORE_STARTS, &[]));
                    };
                    data.check_if_in_the_past(thd, tree.is_alter, time)?;
                    data.ends = Some(time);
                }
            }
        }
        // `check_originator_id`: the source runs it.
        if thd.is_slave_thread() {
            (data.status, data.status_changed) = (EventStatus::ReplicaSideDisabled, true);
        }
        Ok(data)
    }

    /// `check_if_in_the_past`; `true`: the event is not to be made.
    fn check_if_in_the_past(&mut self, thd: &mut Thd, is_alter: bool, time: i64) -> Result<bool, Reported> {
        if time >= query_start_in_secs(thd) {
            return Ok(false);
        }
        match self.on_completion {
            Some(EnumOnCompletion::Drop) => {
                self.do_not_create = true;
                if is_alter {
                    return Err(thd.my_error(ER_EVENT_CANNOT_ALTER_IN_THE_PAST, &[]));
                }
                thd.push_warning(Severity::Note, ER_EVENT_CANNOT_CREATE_IN_THE_PAST, &[]);
                // Its time is kept: what is not made needs none.
                self.execute_at = Some(time);
                return Ok(true);
            }
            Some(EnumOnCompletion::Preserve) if self.status == EventStatus::Enabled => {
                (self.status, self.status_changed) = (EventStatus::Disabled, true);
                thd.push_warning(Severity::Note, ER_EVENT_EXEC_TIME_IN_THE_PAST, &[]);
            }
            None | Some(EnumOnCompletion::Preserve) => {}
        }
        Ok(false)
    }

    /// `check_dates`: ALTER EVENT without ON COMPLETION checks once it knows what the event has.
    fn check_dates(&mut self, thd: &mut Thd, previous: EnumOnCompletion) -> Result<(), Reported> {
        if self.on_completion.is_some() {
            return Ok(());
        }
        self.on_completion = Some(previous);
        for time in [self.ends, self.execute_at].into_iter().flatten() {
            self.check_if_in_the_past(thd, true, time)?;
        }
        Ok(())
    }

    /// `set_event_attributes`, but for names and the body.
    fn set_attributes(&self, thd: &mut Thd, event: &mut Event, is_update: bool) {
        event.last_altered = dd::utils::my_time_t_to_ull_datetime(thd.start_time / 1_000_000);
        event.on_completion = self.on_completion.expect("it is settled");
        if !is_update || self.status_changed {
            event.event_status = status_of(self.status);
        }
        event.originator = GLOBAL.server_id.get();
        thd.time_zone_used |= self.interval.is_some() || self.execute_at.is_some();
        let time_zone = || text(thd.variables.time_zone.as_deref().unwrap_or(b"SYSTEM"));
        if let Some((value, interval)) = self.interval {
            event.time_zone = time_zone();
            event.interval_value = Some(value);
            event.interval_field = Some(interval_field(interval));
            (event.execute_at, event.starts, event.ends) = (None, self.starts, self.ends);
        } else if let Some(execute_at) = self.execute_at {
            event.time_zone = time_zone();
            (event.interval_value, event.interval_field) = (None, None);
            (event.execute_at, event.starts, event.ends) = (Some(execute_at), None, None);
        }
        event.client_collation_id = thd.variables.character_set_client.0.into();
        event.connection_collation_id = thd.variables.collation_connection.0.into();
    }
}

/// `init_interval`
fn init_interval(thd: &mut Thd, text: &Arc<[u8]>, expression: &Expr, interval: IntervalType) -> Result<u32, Reported> {
    use IntervalType::*;
    if matches!(
        interval,
        MinuteMicrosecond | HourMicrosecond | DayMicrosecond | SecondMicrosecond | Microsecond
    ) {
        return Err(thd.my_error(ER_NOT_SUPPORTED_YET, &["MICROSECOND".into()]));
    }
    with_item(thd, text, expression, |cx, item| {
        let Ok(parts) = get_interval_value(cx, item, interval)? else {
            return Err(report_bad_value(cx, "INTERVAL", item));
        };
        let value = match interval {
            Year => parts.year,
            Quarter | Month => parts.month,
            Week | Day => parts.day,
            Hour => parts.hour,
            Minute => parts.minute,
            Second => parts.second,
            YearMonth => parts.year * 12 + parts.month,
            DayHour => parts.day * 24 + parts.hour,
            DayMinute => (parts.day * 24 + parts.hour) * 60 + parts.minute,
            HourSecond | DaySecond => ((parts.day * 24 + parts.hour) * 60 + parts.minute) * 60 + parts.second,
            HourMinute => parts.hour * 60 + parts.minute,
            _ => parts.minute * 60 + parts.second,
        };
        if parts.neg || value == 0 || value > EVEX_MAX_INTERVAL_VALUE {
            return Err(cx.thd.my_error(ER_EVENT_INTERVAL_NOT_POSITIVE_OR_TOO_BIG, &[]));
        }
        Ok(value as u32)
    })
}

fn status_of(status: EventStatus) -> EnumEventStatus {
    match status {
        EventStatus::Enabled => EnumEventStatus::Enabled,
        EventStatus::Disabled => EnumEventStatus::Disabled,
        EventStatus::ReplicaSideDisabled => EnumEventStatus::ReplicaSideDisabled,
    }
}

/// `get_enum_interval_field`, `get_old_interval_type`: the two have another order.
const INTERVALS: [(IntervalType, EnumIntervalField); 20] = [
    (IntervalType::Year, EnumIntervalField::Year),
    (IntervalType::Quarter, EnumIntervalField::Quarter),
    (IntervalType::Month, EnumIntervalField::Month),
    (IntervalType::Week, EnumIntervalField::Week),
    (IntervalType::Day, EnumIntervalField::Day),
    (IntervalType::Hour, EnumIntervalField::Hour),
    (IntervalType::Minute, EnumIntervalField::Minute),
    (IntervalType::Second, EnumIntervalField::Second),
    (IntervalType::Microsecond, EnumIntervalField::Microsecond),
    (IntervalType::YearMonth, EnumIntervalField::YearMonth),
    (IntervalType::DayHour, EnumIntervalField::DayHour),
    (IntervalType::DayMinute, EnumIntervalField::DayMinute),
    (IntervalType::DaySecond, EnumIntervalField::DaySecond),
    (IntervalType::HourMinute, EnumIntervalField::HourMinute),
    (IntervalType::HourSecond, EnumIntervalField::HourSecond),
    (IntervalType::MinuteSecond, EnumIntervalField::MinuteSecond),
    (IntervalType::DayMicrosecond, EnumIntervalField::DayMicrosecond),
    (IntervalType::HourMicrosecond, EnumIntervalField::HourMicrosecond),
    (IntervalType::MinuteMicrosecond, EnumIntervalField::MinuteMicrosecond),
    (IntervalType::SecondMicrosecond, EnumIntervalField::SecondMicrosecond),
];

fn interval_field(interval: IntervalType) -> EnumIntervalField {
    let found = INTERVALS.iter().find(|(of, _)| *of == interval);
    found.expect("every interval is there").1
}

pub fn interval_type(field: EnumIntervalField) -> IntervalType {
    let found = INTERVALS.iter().find(|(_, of)| *of == field);
    found.expect("every interval is there").0
}

/// PREPARE of an event finds what is wrong with its schedule.
pub fn check_schedule(thd: &mut Thd, cpp: Arc<[u8]>, tree: &EventStatement) -> Result<(), Reported> {
    EventParseData::new(thd, &cpp, tree).map(|_| ())
}

/// `CREATE EVENT`, `ALTER EVENT`. `cpp` is the text in which the places of the tree count.
pub fn create_or_alter_event(
    thd: &mut Thd,
    raw: &[u8],
    cpp: Arc<[u8]>,
    mut tree: EventStatement,
) -> Result<(), Reported> {
    let db = database_of(thd, &tree.name)?;
    let name = text(&tree.name.name);
    if let Some(wrong) = tree.comment.as_deref().and_then(invalid_part) {
        let qname = format!("{db}.{name}");
        let args = [
            "event".into(),
            (&qname).into(),
            system_charset_info.csname.into(),
            (&wrong[..]).into(),
        ];
        return Err(thd.my_error(ER_COMMENT_CONTAINS_INVALID_STRING, &args));
    }
    let definer = definer_of(thd, tree.definer.as_deref());
    if let Some(body) = tree.body.as_deref().filter(|_| !tree.is_alter) {
        let names = (&definer.0[..], &definer.1[..]);
        statement_log::set_definition(thd, names, &cpp, tree.definition_begin, body.definition_end);
    }
    check_valid_definer(thd, &AuthId::new(definer.0.as_str(), definer.1.as_str()))?;
    let data = EventParseData::new(thd, &cpp, &tree)?;
    let body = tree.body.take();
    let (definition, definition_utf8) = match &body {
        Some(body) => (body.body.to_vec(), text(&body.body_utf8)),
        None => Default::default(),
    };
    if let Some(body) = body {
        if !matches!(body.code, SpCode::Sql(_)) {
            return Err(thd.my_error(ER_LANGUAGE_COMPONENT_NOT_AVAILABLE, &[]));
        }
        let (texts, ctx) = ((Arc::from(raw), cpp), CreationCtx::of(thd));
        let sp = crate::sp::new_event(thd, &db, &name, *body, texts, ctx, definer.clone())?;
        check_program(thd, &sp)?;
    }
    check_event_access(thd, &db)?;
    if data.do_not_create {
        lock_event(thd, &db, &name)?;
        thd.my_ok(0, 0, b"");
        return Ok(());
    }
    lock_event(thd, &db, &name)?;
    let has_body = !definition.is_empty();
    if tree.is_alter {
        return alter_event(
            thd,
            &db,
            &name,
            &tree,
            data,
            definer,
            (definition, definition_utf8, has_body),
        );
    }
    let Some(schema) = DictionaryClient::acquire_schema(thd, &db)? else {
        return Err(thd.my_error(ER_BAD_DB_ERROR, &[(&db).into()]));
    };
    if DictionaryClient::acquire_event(thd, &db, &name)?.is_some() {
        if !tree.if_not_exists {
            return Err(thd.my_error(ER_EVENT_ALREADY_EXISTS, &[(&name).into()]));
        }
        thd.push_warning(Severity::Note, ER_EVENT_ALREADY_EXISTS, &[(&name).into()]);
        statement_log::is_not_atomic(thd);
        thd.my_ok(0, 0, b"");
        return Ok(());
    }
    let mut event = Event {
        name: name.clone(),
        schema_ref: db.clone(),
        schema_id: schema.id,
        definer_user: definer.0,
        definer_host: definer.1,
        created: dd::utils::my_time_t_to_ull_datetime(thd.start_time / 1_000_000),
        sql_mode: thd.variables.sql_mode,
        definition,
        definition_utf8,
        comment: tree.comment.as_deref().map(text).unwrap_or_default(),
        schema_collation_id: schema_collation(thd, &schema)?,
        ..Event::default()
    };
    data.set_attributes(thd, &mut event, false);
    DictionaryClient::store(thd, Arc::new(event.clone()))?;
    DictionaryClient::commit_modified_objects(thd)?;
    if GLOBAL.event_scheduler.get() != EVENTS_DISABLED {
        EVENT_QUEUE.create_event(thd, EventQueueElement::new(&event));
    }
    thd.my_ok(0, 0, b"");
    Ok(())
}

fn schema_collation(thd: &mut Thd, schema: &Schema) -> Result<dd::ObjectId, Reported> {
    Ok(dd::dd_schema::get_default_db_collation(thd, schema)?.number.into())
}

/// `Events::update_event`, `Event_db_repository::update_event`
fn alter_event(
    thd: &mut Thd,
    db: &str,
    name: &str,
    tree: &EventStatement,
    mut data: EventParseData,
    definer: (String, String),
    (definition, definition_utf8, has_body): (Vec<u8>, String, bool),
) -> Result<(), Reported> {
    let same = |a: &str, b: &str| system_charset_info.strnncoll(a.as_bytes(), b.as_bytes(), false) == 0;
    let mut target = (db.to_owned(), name.to_owned());
    let mut new_schema = None;
    if let Some(new_name) = &tree.rename_to {
        target = (database_of(thd, new_name)?, text(&new_name.name));
        if same(db, &target.0) && same(name, &target.1) {
            return Err(thd.my_error(ER_EVENT_SAME_NAME, &[]));
        }
        check_event_access(thd, &target.0)?;
        lock_event(thd, &target.0, &target.1)?;
        if DictionaryClient::acquire_event(thd, &target.0, &target.1)?.is_some() {
            return Err(thd.my_error(ER_EVENT_ALREADY_EXISTS, &[(&target.1).into()]));
        }
        new_schema = DictionaryClient::acquire_schema(thd, &target.0)?;
        if new_schema.is_none() {
            return Err(thd.my_error(ER_BAD_DB_ERROR, &[(&target.0).into()]));
        }
    }
    let Some(old) = DictionaryClient::acquire_event(thd, db, name)? else {
        return Err(thd.my_error(ER_EVENT_DOES_NOT_EXIST, &[name.into()]));
    };
    crate::sp::check_operates_with(thd, &old.definer_user, &old.definer_host)?;
    data.check_dates(thd, old.on_completion)?;
    let schema = match new_schema {
        Some(schema) => Some(schema),
        None => DictionaryClient::acquire_schema(thd, db)?,
    };
    let schema = schema.expect("the event is in it");
    let mut event = Event {
        name: target.1,
        schema_ref: target.0,
        schema_id: schema.id,
        definer_user: definer.0,
        definer_host: definer.1,
        schema_collation_id: schema_collation(thd, &schema)?,
        ..(*old).clone()
    };
    if has_body {
        event.sql_mode = thd.variables.sql_mode;
        (event.definition, event.definition_utf8) = (definition, definition_utf8);
    }
    if let Some(comment) = &tree.comment {
        event.comment = text(comment);
    }
    data.set_attributes(thd, &mut event, true);
    DictionaryClient::update(thd, Arc::new(event.clone()));
    DictionaryClient::commit_modified_objects(thd)?;
    if GLOBAL.event_scheduler.get() != EVENTS_DISABLED {
        EVENT_QUEUE.update_event(thd, db, name, EventQueueElement::new(&event));
    }
    thd.my_ok(0, 0, b"");
    Ok(())
}

/// `DROP EVENT`
pub fn drop_event(thd: &mut Thd, if_exists: bool, name: &SpName) -> Result<(), Reported> {
    let db = database_of(thd, name)?;
    check_event_access(thd, &db)?;
    drop_named_event(thd, &db, &text(&name.name), if_exists)?;
    thd.my_ok(0, 0, b"");
    Ok(())
}

/// `Events::drop_event`
fn drop_named_event(thd: &mut Thd, db: &str, name: &str, if_exists: bool) -> Result<(), Reported> {
    lock_event(thd, db, name)?;
    match DictionaryClient::acquire_event(thd, db, name)? {
        Some(event) => {
            DictionaryClient::drop(thd, Kind::Event, event.id);
            DictionaryClient::commit_modified_objects(thd)?;
        }
        None if if_exists => {
            thd.push_warning(Severity::Note, ER_SP_DOES_NOT_EXIST, &["Event".into(), name.into()]);
            statement_log::is_not_atomic(thd);
        }
        None => return Err(thd.my_error(ER_EVENT_DOES_NOT_EXIST, &[name.into()])),
    }
    EVENT_QUEUE.drop_event(db, name);
    Ok(())
}

/// `construct_drop_event_sql`
fn drop_statement(thd: &Thd, db: &str, name: &str) -> Vec<u8> {
    let mut out = b"DROP EVENT IF EXISTS".to_vec();
    let items = Items::default();
    let mut p = Printer::new(&items, thd, &mut out, 0);
    p.identifier(db.as_bytes());
    p.text(".");
    p.identifier(name.as_bytes());
    out
}

/// The event has ended: its drop is a statement and a transaction of its own in the log. `has_xid`: the log tells the dictionary's transaction, which
/// the scheduler's own thread does not do, since it runs no statement (`is_sql_command_atomic_ddl`).
pub fn drop_ended_event(thd: &mut Thd, db: &str, name: &str, has_xid: bool) -> Result<(), Reported> {
    let query = drop_statement(thd, db, name);
    // An error of the event does not keep it.
    thd.da().reset_status();
    transaction::trans_commit_implicit(thd)?;
    thd.query_id = next_query_id();
    thd.sql_command = Sqlcom::DropEvent;
    let read_only = std::mem::take(&mut thd.tx_read_only);
    let event = DdlEvent {
        atomic: has_xid,
        ..DdlEvent::default()
    };
    let result = drop_named_event(thd, db, name, false).and_then(|()| {
        session_log::add_to_accessed_dbs(thd, db.as_bytes());
        session_log::write_ddl(thd, &query, &event, 0)
    });
    let result = transaction::statement_ends(thd, result);
    let result = transaction::after_statement(thd, true, result);
    thd.tx_read_only = read_only;
    result
}

/// `reconstruct_interval_expression`: the interval as it was given.
fn interval_expression(interval: IntervalType, value: u64) -> String {
    use IntervalType::*;
    match interval {
        YearMonth => format!("'{}-{}'", value / 12, value % 12),
        DayHour => format!("'{} {}'", value / 24, value % 24),
        HourMinute | MinuteSecond => format!("'{}:{}'", value / 60, value % 60),
        DayMinute => format!("'{} {}:{}'", value / 1440, value % 1440 / 60, value % 60),
        HourSecond => format!("'{}:{}:{}'", value / 3600, value % 3600 / 60, value % 60),
        DaySecond => {
            let (days, rest) = (value / 86400, value % 86400);
            format!("'{days} {}:{}:{}'", rest / 3600, rest % 3600 / 60, rest % 60)
        }
        Quarter => (value / 3).to_string(),
        Week => (value / 7).to_string(),
        _ => value.to_string(),
    }
}

/// `append_datetime`
fn append_datetime(p: &mut Printer, time_zone: &TimeZone, seconds: i64, name: &str) {
    let mut buffer = [0; 64];
    let length = mysys::my_time::my_datetime_to_str(&time_zone.gmt_sec_to_TIME(seconds), &mut buffer, 0);
    p.text(&format!(" {name} '{}'", String::from_utf8_lossy(&buffer[..length])));
}

/// `Event_timed::get_create_event`
fn create_statement(thd: &mut Thd, event: &Event, time_zone: &TimeZone) -> Vec<u8> {
    let mut out = b"CREATE ".to_vec();
    let items = Items::default();
    let mut p = Printer::new(&items, thd, &mut out, 0);
    append_definer(&mut p, (&event.definer_user, &event.definer_host));
    p.text("EVENT ");
    p.identifier(event.name.as_bytes());
    if let (Some(value), Some(field)) = (event.interval_value, event.interval_field) {
        let interval = interval_type(field);
        p.text(" ON SCHEDULE EVERY ");
        p.text(&interval_expression(interval, value.into()));
        p.text(" ");
        p.text(&INTERVAL_NAMES[interval as usize].to_uppercase());
        if let Some(starts) = event.starts {
            append_datetime(&mut p, time_zone, starts, "STARTS");
        }
        if let Some(ends) = event.ends {
            append_datetime(&mut p, time_zone, ends, "ENDS");
        }
    } else {
        append_datetime(&mut p, time_zone, event.execute_at.unwrap_or(0), "ON SCHEDULE AT");
    }
    p.text(match event.on_completion {
        EnumOnCompletion::Drop => " ON COMPLETION NOT PRESERVE ",
        EnumOnCompletion::Preserve => " ON COMPLETION PRESERVE ",
    });
    p.text(match event.event_status {
        EnumEventStatus::Enabled => "ENABLE",
        EnumEventStatus::Disabled => "DISABLE",
        EnumEventStatus::ReplicaSideDisabled => "DISABLE ON REPLICA",
    });
    if !event.comment.is_empty() {
        p.text(" COMMENT ");
        append_unescaped(p.out, event.comment.as_bytes());
    }
    p.text(" DO ");
    p.out.extend(&event.definition);
    out
}

/// `show_create_event`, `send_show_create_event`
pub fn show_create_event(command: Command, name: &SpName) -> Result<(), Reported> {
    let Command { thd, protocol, .. } = command;
    let db = database_of(thd, name)?;
    check_event_access(thd, &db)?;
    let event = load_named_event(thd, &db, &text(&name.name))?;
    let Some(time_zone) = mysys::tztime::my_tz_find(event.time_zone.as_bytes()) else {
        let args = ["mysql".into(), "events".into()];
        return Err(thd.my_error(ER_CANNOT_LOAD_FROM_TABLE_V2, &args));
    };
    let source = create_statement(thd, &event, &time_zone);
    let sql_mode = session::sys_vars::set_to_string(event.sql_mode, SQL_MODE_NAMES);
    let collation = |id: dd::ObjectId| CollationId(id as u16).get().expect("the dictionary names it");
    let client = collation(event.client_collation_id);
    let connection = collation(event.connection_collation_id).m_coll_name;
    let database = collation(event.schema_collation_id).m_coll_name;
    let cs = system_charset_info;
    let zone = event.time_zone.as_bytes();
    let row: [ShownColumn; 7] = [
        ("Event", 64, event.name.as_bytes(), cs),
        ("sql_mode", sql_mode.len(), sql_mode.as_bytes(), cs),
        ("time_zone", zone.len(), zone, cs),
        ("Create Event", source.len(), &source, client),
        ("character_set_client", 64, client.csname.as_bytes(), cs),
        ("collation_connection", 64, connection.as_bytes(), cs),
        ("Database Collation", 64, database.as_bytes(), cs),
    ];
    show_row(thd, protocol, &row)
}

/// `construct_sp_sql` and `parse_sql`: the body of the event as a procedure.
pub fn event_program(thd: &mut Thd, event: &Event) -> Result<SpHead, Reported> {
    let mut source = b"CREATE PROCEDURE ".to_vec();
    let items = Items::default();
    let mut p = Printer::new(&items, thd, &mut source, 0);
    p.identifier(event.name.as_bytes());
    p.text("() SQL SECURITY INVOKER ");
    p.out.extend(&event.definition);
    let collation = |id: dd::ObjectId| CollationId(id as u16);
    let ctx = CreationCtx {
        client: collation(event.client_collation_id),
        connection: collation(event.connection_collation_id),
        database: collation(event.schema_collation_id),
    };
    let definer = (event.definer_user.clone(), event.definer_host.clone());
    let mut sp = crate::sp::sp_compile(thd, &event.schema_ref, &source, event.sql_mode, ctx, definer)?;
    sp.type_ = EnumSpType::Event;
    Ok(sp)
}

/// `Events::init`, `load_events_from_db`. With `no_acl` there are no events.
pub fn init(no_acl: bool) -> bool {
    if GLOBAL.event_scheduler.get() == EVENTS_DISABLED {
        return true;
    }
    if no_acl {
        GLOBAL.event_scheduler.set(EVENTS_DISABLED);
        return true;
    }
    let mut thd = Thd::new(0);
    thd.set_time();
    let loaded = load_events_from_db(&mut thd);
    MdlContext::release_transactional_locks(&mut thd);
    let started = loaded.is_ok() && (GLOBAL.event_scheduler.get() != EVENTS_ON || SCHEDULER.start().is_ok());
    if !started {
        error_log::log_err!(error_log::ERROR_LEVEL, ER_EVENT_SCHEDULER_ERROR_LOADING_FROM_DB);
    }
    started
}

fn load_events_from_db(thd: &mut Thd) -> Result<(), Reported> {
    for schema in DictionaryClient::fetch_global_component_names(thd, Kind::Schema) {
        let Some(schema) = DictionaryClient::acquire_schema(thd, &schema)? else {
            continue;
        };
        for object in DictionaryClient::fetch_schema_components(thd, schema.id, Kind::Event)? {
            let dd::cache::Object::Event(event) = object else {
                continue;
            };
            if EVENT_QUEUE.create_event(thd, EventQueueElement::new(&event)) {
                continue;
            }
            // An event that ended while the server was down.
            let mut ended = EventQueueElement::new(&event);
            ended.compute_next_execution_time(thd);
            if ended.dropped {
                DictionaryClient::drop(thd, Kind::Event, event.id);
                DictionaryClient::commit_modified_objects(thd)?;
            }
        }
    }
    Ok(())
}

/// The server stops: no event begins from now on.
pub fn deinit() {
    if GLOBAL.event_scheduler.get() != EVENTS_DISABLED {
        SCHEDULER.stop();
        EVENT_QUEUE.empty_queue();
    }
}

pub fn drop_schema_events(db: &str) {
    EVENT_QUEUE.drop_schema_events(db);
}

/// SET GLOBAL event_scheduler
pub fn event_scheduler_update(thd: &mut Thd, set: &SetVar, _: VarType) -> Result<(), Reported> {
    if set.save.as_u64() != EVENTS_ON {
        SCHEDULER.stop();
        return Ok(());
    }
    SCHEDULER.start().map_err(|error| {
        GLOBAL.event_scheduler.set(EVENTS_OFF);
        thd.my_error(ER_EVENT_SET_VAR_ERROR, &[error.raw_os_error().unwrap_or(0).into()])
    })
}
