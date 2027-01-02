// Copyright (c) 2002, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4: sql/sp.cc, sql/sp_cache.cc, sql/sql_call.cc, sql/dd/dd_routine.cc, sql/sql_parse.cc (CREATE, ALTER, DROP PROCEDURE
// and FUNCTION).

//! Procedures and functions in the dictionary and in the cache of a session, and their calls.

use crate::lock_tables::is_under_lock_tables;
use crate::mdl::{MdlContext, MdlDuration, MdlRequest, MdlType, Namespace};
use crate::sp_check::check_program;
use crate::sp_head::{Argument, CreationCtx, SpHead, release_locks};
use crate::sp_rcontext::SpRcontext;
use crate::sql_parse::Command;
use crate::sql_prepare;
use crate::sql_table::prepare_sp_create_field;
use crate::statement_log;
use crate::table::{TableName, check_and_convert_db_name};
use crate::thread_tables::{close_thread_tables, lock_tables, open_tables};
use ::handler::{CreateField, Field, Record, TransactionCtx, leave_savepoint_level};
use auth::{
    CheckDb, RoutineType, acl_read, can_operate_with, check_access, check_routine_access, check_valid_definer,
    has_full_view_routine_access, has_partial_view_routine_access, may_access_routine,
};
use dd::cache::Object;
use dd::rj;
use dd::{
    Column, DictionaryClient, EnumParameterMode, EnumRoutineType, EnumSecurityType, EnumSqlDataAccess, Kind, Parameter,
    Routine,
};
use errors::*;
use item::item_func_sp::{FunctionDefinition, StoredFunctions};
use item::item_udf_func::find_udf;
use item::{EvalContext, ItemId, Items, OpenTables, Printer};
use mysys::my_checksum;
use parser::{
    AlterRoutine, CreateRoutine, CreateUdf, EnumSpType, GrammarSelector, LexString, LexUser, LibraryWithAlias,
    PtExprKind, SpChistics, SpCode, SpDataAccess, SpName, SpType, SpVariableMode, Statement, TriggerEvent,
};
use protocol::{Net, Protocol};
use query::{Lex, ParseContext, Resolver, parse_sql, parser_options};
use session::auth_acls::*;
use session::charset::CollationId;
use session::security_ctx::AuthId;
use session::{
    CheckFields, GLOBAL, InternalErrorHandler, Reported, SERVER_MORE_RESULTS_EXISTS, Severity, Slot, SqlCondition,
    Sqlcom, Thd,
};
use std::cell::{Cell, OnceCell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use strings::my_charset_utf8mb3_general_ci as system_charset_info;

/// `MYSQL_STORED_ROUTINE_COMMENT_LENGTH`
const COMMENT_LENGTH: usize = 65535;

/// `SP_TYPE_STRING`
pub fn type_name(type_: EnumSpType) -> &'static str {
    match type_ {
        EnumSpType::Function => "FUNCTION",
        EnumSpType::Procedure => "PROCEDURE",
        EnumSpType::Trigger => "TRIGGER",
        EnumSpType::Event => "EVENT",
        EnumSpType::Library => "LIBRARY",
    }
}

fn routine_type(type_: EnumSpType) -> (EnumRoutineType, Namespace) {
    match type_ {
        EnumSpType::Function => (EnumRoutineType::Function, Namespace::Function),
        EnumSpType::Library => (EnumRoutineType::Library, Namespace::Library),
        _ => (EnumRoutineType::Procedure, Namespace::Procedure),
    }
}

/// The same for the privileges.
fn acl_type(type_: EnumSpType) -> RoutineType {
    match type_ {
        EnumSpType::Function => RoutineType::Function,
        EnumSpType::Library => RoutineType::Library,
        _ => RoutineType::Procedure,
    }
}

/// `check_routine_access`
fn check_access_to(thd: &mut Thd, want: u64, type_: EnumSpType, db: &str, name: &str) -> Result<(), Reported> {
    check_routine_access(thd, want, db.as_bytes(), name.as_bytes(), acl_type(type_))
}

/// `can_operate_with(definer, SYSTEM_USER)`: the objects of such an account are only for those who are one.
pub fn check_operates_with(thd: &mut Thd, user: &str, host: &str) -> Result<(), Reported> {
    match acl_read() {
        Some(acl) => can_operate_with(thd, &acl, &AuthId::new(user, host), "SYSTEM_USER", true),
        None => Ok(()),
    }
}

/// Routines are found without regard to case.
fn lock_name(name: &str) -> String {
    let mut name = name.as_bytes().to_vec();
    system_charset_info.casedn_str(&mut name);
    String::from_utf8_lossy(&name).into_owned()
}

/// `lock_object_name`
fn lock_object_name(thd: &mut Thd, type_: EnumSpType, db: &str, name: &str) -> Result<(), Reported> {
    if is_under_lock_tables(thd) {
        return Err(thd.my_error(ER_LOCK_OR_ACTIVE_TRANSACTION, &[]));
    }
    crate::lock::mdl_lock_schema(thd, db, MdlDuration::Transaction)?;
    let space = routine_type(type_).1;
    let request = MdlRequest::new(
        space,
        db,
        &lock_name(name),
        MdlType::Exclusive,
        MdlDuration::Transaction,
    );
    MdlContext::acquire_lock(thd, &request)
}

/// `lock_db_routines`, `Events::lock_schema_events`: DROP DATABASE waits for those who use the programs in it.
pub fn lock_schema_programs(thd: &mut Thd, schema_id: dd::ObjectId, db: &str) -> Result<(), Reported> {
    let mut requests = Vec::new();
    for kind in [Kind::Routine, Kind::Event] {
        for object in DictionaryClient::fetch_schema_components(thd, schema_id, kind)? {
            let (space, name) = match &object {
                Object::Routine(routine) => {
                    let space = match routine.routine_type {
                        EnumRoutineType::Function => Namespace::Function,
                        EnumRoutineType::Procedure => Namespace::Procedure,
                        EnumRoutineType::Library => Namespace::Library,
                    };
                    (space, &routine.name)
                }
                Object::Event(event) => (Namespace::Event, &event.name),
                _ => continue,
            };
            let (x, transaction) = (MdlType::Exclusive, MdlDuration::Transaction);
            requests.push(MdlRequest::new(space, db, &lock_name(name), x, transaction));
        }
    }
    MdlContext::acquire_locks(thd, requests)
}

/// The database of a name, which is the current one where none is given (`LEX::copy_db_to`).
pub(crate) fn database_of(thd: &mut Thd, name: &SpName) -> Result<String, Reported> {
    let db = match &name.db {
        Some(db) => db.to_vec(),
        None => match thd.db() {
            Some(db) => db.to_vec(),
            None => return Err(thd.my_error(ER_NO_DB_ERROR, &[])),
        },
    };
    check_and_convert_db_name(thd, &db)
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

// The cache.

/// `sp_cache_invalidate`: what the sessions have in their caches is out of date.
static CACHE_VERSION: AtomicU64 = AtomicU64::new(0);

pub fn sp_cache_invalidate() {
    CACHE_VERSION.fetch_add(1, Relaxed);
}

/// `sp_proc_cache`, `sp_func_cache`
#[derive(Default)]
struct SpCache {
    version: u64,
    programs: HashMap<(EnumRoutineType, String, String), Rc<SpHead>>,
}

impl Slot for SpCache {}

/// `sp_find_routine`: from the cache, or from the dictionary with a lock on its name; `None`: there is none.
pub fn sp_find_routine(thd: &mut Thd, type_: EnumSpType, db: &str, name: &str) -> Result<Option<Rc<SpHead>>, Reported> {
    let (dd_type, space) = routine_type(type_);
    let request = MdlRequest::new(space, db, &lock_name(name), MdlType::Shared, MdlDuration::Transaction);
    MdlContext::acquire_lock(thd, &request)?;
    let version = CACHE_VERSION.load(Relaxed);
    let key = (dd_type, db.to_owned(), lock_name(name));
    let cache = thd.slot::<SpCache>();
    if cache.version != version {
        // `sp_cache_flush_obsolete`: one that runs goes on.
        cache.programs.retain(|_, sp| sp.invoked.get() > 0);
        cache.version = version;
    }
    if let Some(sp) = cache.programs.get(&key) {
        return Ok(Some(sp.clone()));
    }
    let Some(routine) = DictionaryClient::acquire_routine(thd, db, dd_type, name)? else {
        return Ok(None);
    };
    let sp = Rc::new(db_load_routine(thd, type_, db, &routine)?);
    let limit = GLOBAL.stored_program_cache.get() as usize;
    let cache = thd.slot::<SpCache>();
    if cache.programs.len() > limit {
        cache.programs.clear();
    }
    cache.programs.insert(key, sp.clone());
    Ok(Some(sp))
}

/// `db_load_routine`: from the dictionary to a program.
fn db_load_routine(thd: &mut Thd, type_: EnumSpType, db: &str, routine: &Routine) -> Result<SpHead, Reported> {
    let collation = |id: dd::ObjectId| CollationId(id as u16);
    let creation_ctx = CreationCtx {
        client: collation(routine.client_collation_id),
        connection: collation(routine.connection_collation_id),
        database: collation(routine.schema_collation_id),
    };
    let chistics = chistics_of(routine);
    let source = create_string(thd, type_, routine, &chistics, (false, None));
    let definer = (routine.definer_user.clone(), routine.definer_host.clone());
    sp_compile(thd, db, &source, routine.sql_mode, creation_ctx, definer)
}

/// `sp_compile`: parses the text of a stored program as it was when it was made.
pub fn sp_compile(
    thd: &mut Thd,
    db: &str,
    source: &[u8],
    sql_mode: u64,
    creation_ctx: CreationCtx,
    definer: (String, String),
) -> Result<SpHead, Reported> {
    let caller_ctx = creation_ctx.set(thd);
    let caller_mode = std::mem::replace(&mut thd.variables.sql_mode, sql_mode);
    let caller_program = thd.sp_runtime_ctx.take();
    let sp = compile(thd, db, source, creation_ctx, definer);
    thd.sp_runtime_ctx = caller_program;
    thd.variables.sql_mode = caller_mode;
    caller_ctx.set(thd);
    sp
}

/// It warned when the program was made.
struct SilenceDeprecatedWarning;

impl InternalErrorHandler for SilenceDeprecatedWarning {
    fn handle_condition(&mut self, condition: &mut SqlCondition) -> bool {
        condition.severity == Severity::Warning
            && matches!(
                condition.mysql_errno,
                ER_WARN_DEPRECATED_SYNTAX | ER_WARN_DEPRECATED_SYNTAX_NO_REPLACEMENT
            )
    }
    fn as_any(self: Box<Self>) -> Box<dyn std::any::Any> {
        self
    }
}

fn compile(
    thd: &mut Thd,
    db: &str,
    source: &[u8],
    creation_ctx: CreationCtx,
    definer: (String, String),
) -> Result<SpHead, Reported> {
    let options = parser::ParserOptions {
        selector: GrammarSelector::Statement,
        ..parser_options(thd)?
    };
    // What the parser has to say comes beside what the statement has said already.
    let conditions = std::mem::take(&mut thd.da().conditions);
    let counts = thd.da().counts;
    thd.push_internal_handler(Box::new(SilenceDeprecatedWarning));
    let parsed = parse_sql(thd, source, &options);
    thd.pop_internal_handler();
    if let Ok((_, has_conditions)) = &parsed {
        let da = thd.da();
        da.conditions.splice(0..0, conditions);
        if *has_conditions {
            da.counts.iter_mut().zip(counts).for_each(|(new, old)| *new += old);
        }
    }
    let parsed = parsed?.0;
    let cpp: Arc<[u8]> = parsed.cpp.text(source).into();
    let raw: Arc<[u8]> = source.into();
    let mut new_is_read_only = false;
    let (type_, name, chistics, body, returns) = match parsed.statement {
        Statement::CreateRoutine(routine) => {
            let routine = *routine;
            (
                routine.type_,
                routine.name,
                *routine.chistics,
                routine.body,
                routine.returns,
            )
        }
        Statement::CreateTrigger(trigger) => {
            let trigger = *trigger;
            new_is_read_only = !trigger.is_before || trigger.event == TriggerEvent::Delete;
            (
                EnumSpType::Trigger,
                trigger.name,
                SpChistics::default(),
                trigger.body,
                None,
            )
        }
        _ => unreachable!("it was made of a stored program"),
    };
    let name = text(&name.name);
    let returns = returns.map(|(type_, collation)| SpType { type_, collation });
    let texts = (raw, cpp);
    new_sp_head(
        thd,
        type_,
        db,
        &name,
        chistics,
        body,
        returns.as_ref(),
        texts,
        creation_ctx,
        definer,
        new_is_read_only,
    )
}

/// The program of a tree, with the types of its variables settled.
fn new_sp_head(
    thd: &mut Thd,
    type_: EnumSpType,
    db: &str,
    name: &str,
    chistics: SpChistics,
    body: parser::SpBody,
    returns: Option<&SpType>,
    (raw_text, text): (Arc<[u8]>, Arc<[u8]>),
    creation_ctx: CreationCtx,
    definer: (String, String),
    new_is_read_only: bool,
) -> Result<SpHead, Reported> {
    let flags = body.flags;
    let (SpCode::Sql(program) | SpCode::External(program)) = body.code;
    let mut columns = Vec::new();
    for variable in program.contexts.variables() {
        let type_ = variable.type_.as_ref().expect("its declaration was read");
        columns.push(create_field(thd, &self::text(&variable.name), type_)?);
    }
    let variables = query::share_of_columns(thd, &columns)?;
    let result = match returns {
        None => None,
        Some(returns) => {
            let field = create_field(thd, name, returns)?;
            Some(query::share_of_columns(thd, &[field])?)
        }
    };
    let states = program.instructions.iter().map(|_| RefCell::default()).collect();
    Ok(SpHead {
        type_,
        db: db.to_owned(),
        name: name.to_owned(),
        sql_mode: thd.variables.sql_mode,
        creation_ctx,
        chistics,
        definer,
        program: *program,
        raw_text,
        text,
        variables,
        result: RefCell::new(result),
        returns: returns.cloned(),
        states,
        invoked: Cell::new(0),
        flags,
        new_is_read_only,
        used: OnceCell::new(),
    })
}

/// The program of `CREATE TRIGGER`.
pub fn new_trigger(
    thd: &mut Thd,
    db: &str,
    name: &str,
    body: parser::SpBody,
    texts: (Arc<[u8]>, Arc<[u8]>),
    creation_ctx: CreationCtx,
    definer: (String, String),
    new_is_read_only: bool,
) -> Result<SpHead, Reported> {
    let (type_, chistics) = (EnumSpType::Trigger, SpChistics::default());
    new_sp_head(
        thd,
        type_,
        db,
        name,
        chistics,
        body,
        None,
        texts,
        creation_ctx,
        definer,
        new_is_read_only,
    )
}

/// The program of `CREATE EVENT`.
pub fn new_event(
    thd: &mut Thd,
    db: &str,
    name: &str,
    body: parser::SpBody,
    texts: (Arc<[u8]>, Arc<[u8]>),
    creation_ctx: CreationCtx,
    definer: (String, String),
) -> Result<SpHead, Reported> {
    let (type_, chistics) = (EnumSpType::Event, SpChistics::default());
    new_sp_head(
        thd,
        type_,
        db,
        name,
        chistics,
        body,
        None,
        texts,
        creation_ctx,
        definer,
        false,
    )
}

/// `Create_field::init` and `prepare_sp_create_field` of a variable, a parameter, or the value of a function.
fn create_field(thd: &mut Thd, name: &str, type_: &SpType) -> Result<CreateField, Reported> {
    let t = &type_.type_;
    let database = thd.variables.collation_database.get();
    let charset = type_.collation.or(t.charset).or(database);
    let mut field = query::create_field::field_of_type(thd, "", t, charset, type_.collation.is_some())?;
    prepare_sp_create_field(thd, &mut field)?;
    field.field_name = name.to_owned();
    field.is_nullable = true;
    Ok(field)
}

// CREATE, ALTER, DROP.

/// `sp_process_definer`: who the program belongs to.
pub fn definer_of(thd: &Thd, definer: Option<&LexUser>) -> (String, String) {
    match definer {
        Some(LexUser {
            user: Some(user), host, ..
        }) => (text(user), host.as_ref().map_or("%".to_owned(), |host| text(host))),
        _ => {
            let (user, host) = thd.default_definer();
            (text(user), text(host))
        }
    }
}

/// `is_invalid_string`: the first wrong bytes of a text that is no `utf8mb3`, for a message.
pub fn invalid_part(value: &[u8]) -> Option<Vec<u8>> {
    let (good, wrong) = system_charset_info.well_formed_len(value, usize::MAX);
    (wrong || good < value.len())
        .then(|| strings::convert_to_printable(64, &value[good..value.len().min(good + 3)], strings::my_charset_bin, 6))
}

pub(crate) fn check_comment(thd: &mut Thd, what: &str, qname: &str, comment: &[u8]) -> Result<(), Reported> {
    if let Some(wrong) = invalid_part(comment) {
        let csname = system_charset_info.csname;
        let args = [what.into(), qname.into(), csname.into(), (&wrong[..]).into()];
        return Err(thd.my_error(ER_COMMENT_CONTAINS_INVALID_STRING, &args));
    }
    if system_charset_info.numchars(comment) > COMMENT_LENGTH {
        let args = [comment.into(), (COMMENT_LENGTH as u32).into()];
        return Err(thd.my_error(ER_TOO_LONG_ROUTINE_COMMENT, &args));
    }
    Ok(())
}

/// `SQLCOM_CREATE_PROCEDURE`, `sp_create_routine`. `raw` and `cpp` are the text with and without comments.
pub fn create_routine(thd: &mut Thd, raw: &[u8], cpp: Arc<[u8]>, create: CreateRoutine) -> Result<(), Reported> {
    let type_ = create.type_;
    let db = database_of(thd, &create.name)?;
    let name = text(&create.name.name);
    check_access(thd, CREATE_PROC_ACL, CheckDb::Name(db.as_bytes()), false)?;
    if type_ == EnumSpType::Function && find_udf(name.as_bytes()).is_some() {
        thd.push_warning(Severity::Note, ER_WARN_SF_UDF_NAME_COLLISION, &[(&name).into()]);
    }
    let definer = definer_of(thd, create.definer.as_deref());
    check_valid_definer(thd, &AuthId::new(definer.0.as_str(), definer.1.as_str()))?;
    let params_text = cpp[create.params_text.range()].to_vec();
    let is_sql = matches!(create.body.code, SpCode::Sql(_));
    let mut imports = create.chistics.imported_libraries.clone().unwrap_or_default();
    let (body, body_utf8) = (create.body.body.clone(), create.body.body_utf8.clone());
    let chistics = (*create.chistics).clone();
    let mut ctx = CreationCtx::of(thd);
    if !is_sql {
        thd.push_warning(Severity::Warning, ER_LANGUAGE_COMPONENT_NOT_AVAILABLE, &[]);
        for import in &mut imports {
            // Without a database it is the one of the routine.
            import.name.db.get_or_insert_with(|| db.as_str().into());
            let (db, name) = (database_of(thd, &import.name)?, self::text(&import.name.name));
            check_access_to(thd, EXECUTE_ACL, EnumSpType::Library, &db, &name)?;
            if !library_exists(thd, &db, &name)? {
                return Err(thd.my_error(ER_SP_DOES_NOT_EXIST, &["LIBRARY".into(), (&name).into()]));
            }
        }
        // `convert_if_not_utf8mb4`
        for id in [&mut ctx.client, &mut ctx.connection] {
            if id.get().is_none_or(|cs| cs.csname != "utf8mb4") {
                *id = CollationId(strings::my_charset_utf8mb4_0900_ai_ci.number as u16);
            }
        }
    }
    let texts = (Arc::from(raw), cpp);
    let returns = create.returns.map(|(type_, collation)| SpType { type_, collation });
    let sp = new_sp_head(
        thd,
        type_,
        &db,
        &name,
        chistics.clone(),
        create.body,
        returns.as_ref(),
        texts,
        ctx,
        definer.clone(),
        false,
    )?;
    check_program(thd, &sp)?;
    if is_sql && !imports.is_empty() {
        let language = chistics.language.as_deref().unwrap_or(b"SQL").to_vec();
        return Err(thd.my_error(ER_LIBRARIES_NOT_SUPPORTED, &[(&language[..]).into()]));
    }
    let now = dd::utils::my_time_t_to_ull_datetime(thd.start_time / 1_000_000);
    let root = sp.program.contexts.root();
    let mut names = Vec::new();
    let mut fields = Vec::new();
    if let Some(returns) = &returns {
        fields.push(create_field(thd, "", returns)?);
        names.push(None);
    }
    for i in 0..root.context_var_count() as usize {
        let variable = root.variable(i);
        let type_ = variable.type_.as_ref().expect("its declaration was read");
        fields.push(create_field(thd, &text(&variable.name), type_)?);
        names.push(Some((variable.name.as_bytes(), variable.mode)));
    }
    let columns = dd::dd_table::fill_dd_columns_from_create_fields(thd, &fields)?;
    let mut parameters: Vec<_> = columns
        .into_iter()
        .zip(names)
        .map(|(c, name)| parameter(c, name))
        .collect();
    for (i, parameter) in parameters.iter_mut().enumerate() {
        parameter.ordinal_position = i as u32 + 1;
    }
    let mut options = dd::Properties::default();
    if !imports.is_empty() {
        options.set("libraries", imported_libraries_to_json(thd, &imports)?);
    }
    let mut routine = Routine {
        name,
        schema_ref: db.clone(),
        routine_type: routine_type(type_).0,
        sql_data_access: data_access(chistics.daccess.unwrap_or(SpDataAccess::ContainsSql)),
        security_type: security_type(chistics.suid.unwrap_or(true)),
        is_deterministic: chistics.detistic.unwrap_or(false),
        sql_mode: thd.variables.sql_mode,
        created: now,
        last_altered: now,
        definition: body.into(),
        definition_utf8: text(&body_utf8),
        parameter_str: params_text,
        definer_user: definer.0,
        definer_host: definer.1,
        comment: chistics.comment.as_deref().map(text).unwrap_or_default(),
        external_language: text(chistics.language.as_deref().unwrap_or(b"SQL")),
        options,
        parameters,
        client_collation_id: ctx.client.0.into(),
        connection_collation_id: ctx.connection.0.into(),
        ..Routine::default()
    };
    let before_name = (create.if_not_exists, create.name.db.is_some());
    set_log_text(thd, type_, &routine, before_name);
    if is_there_already(thd, type_, &db, &routine.name, create.if_not_exists)? {
        return Ok(());
    }
    if type_ == EnumSpType::Function {
        let is_safe = chistics.detistic == Some(true)
            || matches!(chistics.daccess, Some(SpDataAccess::NoSql | SpDataAccess::ReadsSqlData));
        if !is_safe && GLOBAL.log_bin.get() && !GLOBAL.log_bin_trust_function_creators.get() {
            return Err(thd.my_error(ER_BINLOG_UNSAFE_ROUTINE, &[]));
        }
        check_trust_function_creators(thd)?;
    }
    if let Some(wrong) = invalid_part(&body_utf8) {
        let csname = system_charset_info.csname;
        let args = [
            "stored routine".into(),
            (&db).into(),
            (&routine.name).into(),
            csname.into(),
            (&wrong[..]).into(),
        ];
        return Err(thd.my_error(ER_DEFINITION_CONTAINS_INVALID_STRING, &args));
    }
    if let Some(comment) = &chistics.comment {
        check_comment(thd, "stored routine", &sp.qname(), comment)?;
    }
    let Some(schema) = DictionaryClient::acquire_schema(thd, &db)? else {
        return Err(thd.my_error(ER_BAD_DB_ERROR, &[(&db).into()]));
    };
    routine.schema_id = schema.id;
    routine.schema_collation_id = dd::dd_schema::get_default_db_collation(thd, &schema)?.number.into();
    store_routine(thd, type_, db, routine)
}

/// `check_routine_already_exists`, under the lock that the statement keeps; then the answer has been given.
pub(crate) fn is_there_already(
    thd: &mut Thd,
    type_: EnumSpType,
    db: &str,
    name: &str,
    if_not_exists: bool,
) -> Result<bool, Reported> {
    let args = [type_name(type_).into(), name.into()];
    if lock_object_name(thd, type_, db, name).is_err() {
        return Err(thd.my_error(ER_SP_STORE_FAILED, &args));
    }
    if DictionaryClient::acquire_routine(thd, db, routine_type(type_).0, name)?.is_none() {
        return Ok(false);
    }
    if !if_not_exists {
        return Err(thd.my_error(ER_SP_ALREADY_EXISTS, &args));
    }
    thd.push_warning(Severity::Note, ER_SP_ALREADY_EXISTS, &args);
    statement_log::is_not_atomic(thd);
    thd.my_ok(0, 0, b"");
    Ok(true)
}

/// `sp_binlog_create_routine_stmt`. `before_name`: the statement says IF NOT EXISTS, and it names the database.
pub(crate) fn set_log_text(thd: &mut Thd, type_: EnumSpType, routine: &Routine, before_name: (bool, bool)) {
    if !GLOBAL.log_bin.get() {
        return;
    }
    let before_name = (before_name.0, before_name.1.then_some(&routine.schema_ref[..]));
    let text = match type_ {
        EnumSpType::Library => create_library_string(thd, routine, before_name),
        _ => create_string(thd, type_, routine, &chistics_of(routine), before_name),
    };
    statement_log::set_text(thd, text);
}

/// The end of `CREATE`: into the dictionary, and its maker may use it.
pub(crate) fn store_routine(
    thd: &mut Thd,
    type_: EnumSpType,
    db: String,
    mut routine: Routine,
) -> Result<(), Reported> {
    let name = routine.name.clone();
    routine.external_language.make_ascii_uppercase();
    let stored = DictionaryClient::store(thd, Arc::new(routine));
    if stored
        .and_then(|_| DictionaryClient::commit_modified_objects(thd))
        .is_err()
    {
        return Err(thd.my_error(ER_SP_STORE_FAILED, &[type_name(type_).into(), (&name).into()]));
    }
    sp_cache_invalidate();
    let kind = acl_type(type_);
    let id = TableName { db, table_name: name };
    let (db, name) = (id.db.as_bytes(), id.table_name.as_bytes());
    if GLOBAL.automatic_sp_privileges.get()
        && !thd.security_ctx.skip_grants
        && !may_access_routine(thd, DEFAULT_CREATE_PROC_ACLS, db, name, kind)
    {
        let granted = crate::auth::sp_grant_privileges(thd, &id, kind);
        // The GRANT in the statement takes what the statement warned of.
        thd.da().reset_conditions();
        if granted.is_err() {
            thd.push_warning(Severity::Warning, ER_PROC_AUTO_GRANT_FAIL, &[]);
            thd.da().reset_status();
        }
    }
    thd.my_ok(0, 0, b"");
    Ok(())
}

fn data_access(access: SpDataAccess) -> EnumSqlDataAccess {
    match access {
        SpDataAccess::ContainsSql => EnumSqlDataAccess::ContainsSql,
        SpDataAccess::NoSql => EnumSqlDataAccess::NoSql,
        SpDataAccess::ReadsSqlData => EnumSqlDataAccess::ReadsSqlData,
        SpDataAccess::ModifiesSqlData => EnumSqlDataAccess::ModifiesSqlData,
    }
}

fn security_type(is_definer: bool) -> EnumSecurityType {
    match is_definer {
        true => EnumSecurityType::Definer,
        false => EnumSecurityType::Invoker,
    }
}

/// `fill_parameter_info_from_field`; without a name it is the value of a function.
fn parameter(column: Column, name: Option<(&[u8], SpVariableMode)>) -> Parameter {
    Parameter {
        name: name.map_or_else(String::new, |(name, _)| text(name)),
        is_name_null: name.is_none(),
        parameter_mode: match name {
            Some((_, SpVariableMode::Out)) => EnumParameterMode::Out,
            Some((_, SpVariableMode::Inout)) => EnumParameterMode::Inout,
            _ => EnumParameterMode::In,
        },
        parameter_mode_null: name.is_none(),
        data_type: column.type_,
        data_type_utf8: column.column_type_utf8,
        is_zerofill: column.is_zerofill,
        is_unsigned: column.is_unsigned,
        char_length: column.char_length,
        numeric_precision: column.numeric_precision,
        numeric_precision_null: column.numeric_precision == 0,
        numeric_scale: column.numeric_scale,
        numeric_scale_null: column.numeric_scale_null,
        datetime_precision: column.datetime_precision,
        datetime_precision_null: column.datetime_precision_null != 0,
        elements: column.elements,
        collation_id: column.collation_id,
        ..Parameter::default()
    }
}

/// `SQLCOM_ALTER_PROCEDURE`, `sp_update_routine`, `dd::alter_routine`
pub fn alter_routine(thd: &mut Thd, alter: &AlterRoutine) -> Result<(), Reported> {
    let (type_, chistics) = (alter.type_, &alter.chistics);
    let db = database_of(thd, &alter.name)?;
    let name = text(&alter.name.name);
    let what = type_name(type_);
    check_access_to(thd, ALTER_PROC_ACL, type_, &db, &name)?;
    if lock_object_name(thd, type_, &db, &name).is_err() {
        return Err(thd.my_error(ER_SP_CANT_ALTER, &[what.into(), (&name).into()]));
    }
    let qname = format!("{db}.{name}");
    let Some(routine) = DictionaryClient::acquire_routine(thd, &db, routine_type(type_).0, &name)? else {
        return Err(thd.my_error(ER_SP_DOES_NOT_EXIST, &[what.into(), (&qname).into()]));
    };
    if let Some(comment) = &chistics.comment {
        check_comment(thd, what, &qname, comment)?;
    }
    check_operates_with(thd, &routine.definer_user, &routine.definer_host)?;
    let changes = matches!(
        chistics.daccess,
        Some(SpDataAccess::ContainsSql | SpDataAccess::ModifiesSqlData)
    );
    let trusts = !GLOBAL.log_bin.get() || GLOBAL.log_bin_trust_function_creators.get();
    if type_ == EnumSpType::Function && changes && !trusts && !routine.is_deterministic {
        return Err(thd.my_error(ER_BINLOG_UNSAFE_ROUTINE, &[]));
    }
    let mut routine = (*routine).clone();
    let imports = chistics.imported_libraries.as_deref();
    for import in imports.unwrap_or_default() {
        let (db, name) = (database_of(thd, &import.name)?, text(&import.name.name));
        if !may_import(thd, &db, &name)? {
            return Err(thd.my_error(ER_SP_DOES_NOT_EXIST, &["LIBRARY".into(), (&name).into()]));
        }
    }
    routine.last_altered = dd::utils::my_time_t_to_ull_datetime(thd.start_time / 1_000_000);
    if let Some(is_definer) = chistics.suid {
        routine.security_type = security_type(is_definer);
    }
    if let Some(access) = chistics.daccess {
        routine.sql_data_access = data_access(access);
    }
    if let Some(language) = &chistics.language
        && !language.eq_ignore_ascii_case(routine.external_language.as_bytes())
    {
        thd.my_error(ER_SP_NO_ALTER_LANGUAGE, &[]);
        return Err(thd.my_error(ER_SP_CANT_ALTER, &[what.into(), (&qname).into()]));
    }
    // MySQL does not see an empty one.
    if let Some(comment) = chistics.comment.as_ref().filter(|comment| !comment.is_empty()) {
        routine.comment = text(comment);
    }
    match imports {
        None => {}
        Some([]) => routine.options.remove("libraries"),
        Some(imports) => routine
            .options
            .set("libraries", imported_libraries_to_json(thd, imports)?),
    }
    DictionaryClient::update(thd, Arc::new(routine));
    if DictionaryClient::commit_modified_objects(thd).is_err() {
        return Err(thd.my_error(ER_SP_CANT_ALTER, &[what.into(), (&qname).into()]));
    }
    sp_cache_invalidate();
    thd.my_ok(0, 0, b"");
    Ok(())
}

/// `mysql_create_function` of a loadable function that is there
pub fn udf_exists(thd: &mut Thd, udf: &CreateUdf) -> Result<(), Reported> {
    let args = [udf.name.as_bytes().into()];
    if !udf.if_not_exists {
        return Err(thd.my_error(ER_UDF_EXISTS, &args));
    }
    thd.push_warning(Severity::Note, ER_UDF_EXISTS, &args);
    thd.my_ok(0, 0, b"");
    Ok(())
}

/// `SQLCOM_DROP_PROCEDURE`, `sp_drop_routine`
pub fn drop_routine(thd: &mut Thd, type_: EnumSpType, if_exists: bool, name: &SpName) -> Result<(), Reported> {
    let what = type_name(type_);
    if type_ == EnumSpType::Function && name.db.is_none() && find_udf(&name.name).is_some() {
        check_access(thd, DELETE_ACL, CheckDb::Name(b"mysql"), false)?;
        // `mysql_drop_function`: none of ours comes from a library.
        thd.my_error(ER_UDF_DROP_DYNAMICALLY_REGISTERED, &[]);
        let args = ["FUNCTION (UDF)".into(), name.name.as_bytes().into()];
        return Err(thd.my_error(ER_SP_DROP_FAILED, &args));
    }
    if type_ == EnumSpType::Function && name.db.is_none() && thd.db().is_none() {
        // Without a database it could only be a loadable function.
        let args = ["FUNCTION (UDF)".into(), name.name.as_bytes().into()];
        if if_exists {
            thd.push_warning(Severity::Note, ER_SP_DOES_NOT_EXIST, &args);
            thd.my_ok(0, 0, b"");
            return Ok(());
        }
        return Err(thd.my_error(ER_NO_DB_ERROR, &[]));
    }
    let db = database_of(thd, name)?;
    let name = text(&name.name);
    check_access_to(thd, ALTER_PROC_ACL, type_, &db, &name)?;
    lock_object_name(thd, type_, &db, &name)?;
    let Some(routine) = DictionaryClient::acquire_routine(thd, &db, routine_type(type_).0, &name)? else {
        let qname = format!("{db}.{name}");
        let args = [what.into(), (&qname).into()];
        if if_exists {
            thd.push_warning(Severity::Note, ER_SP_DOES_NOT_EXIST, &args);
            statement_log::did_nothing(thd);
            thd.my_ok(0, 0, b"");
            return Ok(());
        }
        return Err(thd.my_error(ER_SP_DOES_NOT_EXIST, &args));
    };
    check_operates_with(thd, &routine.definer_user, &routine.definer_host)?;
    DictionaryClient::drop(thd, Kind::Routine, routine.id);
    let revokes = GLOBAL.automatic_sp_privileges.get() && !thd.security_ctx.skip_grants;
    if let Err(reported) = DictionaryClient::commit_modified_objects(thd) {
        // The REVOKE of the statement sees its error, and fails.
        if revokes {
            thd.push_warning(Severity::Warning, ER_PROC_AUTO_REVOKE_FAIL, &[]);
            return Err(reported);
        }
        let qname = format!("{db}.{name}");
        return Err(thd.my_error(ER_SP_DROP_FAILED, &[what.into(), (&qname).into()]));
    }
    sp_cache_invalidate();
    let id = TableName { db, table_name: name };
    if revokes && crate::auth::sp_revoke_privileges(thd, &id, acl_type(type_)).is_err() {
        thd.push_warning(Severity::Warning, ER_PROC_AUTO_REVOKE_FAIL, &[]);
        thd.da().reset_status();
    }
    thd.my_ok(0, 0, b"");
    Ok(())
}

// Text.

/// `prepare_sp_chistics_from_dd_routine`
fn chistics_of(routine: &Routine) -> SpChistics {
    SpChistics {
        comment: (!routine.comment.is_empty()).then(|| routine.comment.as_str().into()),
        language: Some(routine.external_language.as_str().into()),
        suid: Some(routine.security_type == EnumSecurityType::Definer),
        detistic: Some(routine.is_deterministic),
        daccess: Some(match routine.sql_data_access {
            EnumSqlDataAccess::ContainsSql => SpDataAccess::ContainsSql,
            EnumSqlDataAccess::NoSql => SpDataAccess::NoSql,
            EnumSqlDataAccess::ReadsSqlData => SpDataAccess::ReadsSqlData,
            EnumSqlDataAccess::ModifiesSqlData => SpDataAccess::ModifiesSqlData,
        }),
        imported_libraries: routine.options.get_str("libraries").map(imported_libraries),
    }
}

/// `create_options_string`: the libraries of a routine as the dictionary keeps them.
fn imported_libraries_to_json(thd: &mut Thd, libraries: &[LibraryWithAlias]) -> Result<String, Reported> {
    let mut json = rj::Writer::default();
    json.start_array();
    for library in libraries {
        let schema = database_of(thd, &library.name)?;
        json.start_object();
        json.key("name");
        json.string(&library.name.name);
        if let Some(alias) = library.alias.as_ref().filter(|alias| !alias.is_empty()) {
            json.key("alias");
            json.string(alias);
        }
        json.key("schema");
        json.string(schema.as_bytes());
        json.end_object();
    }
    json.end_array();
    Ok(text(&json.into_bytes()))
}

/// `get_imported_libraries`: back from there.
fn imported_libraries(json: &str) -> Vec<LibraryWithAlias> {
    let Some(rj::Json::Array(libraries)) = rj::Json::parse(json.as_bytes()) else {
        return Vec::new();
    };
    let of = |library: &rj::Json| {
        let text = |key| library.get(key).and_then(rj::Json::as_bytes).map(LexString::from);
        let (db, name) = (text("schema"), text("name")?);
        Some(LibraryWithAlias {
            name: SpName { db, name },
            alias: text("alias"),
        })
    };
    libraries.iter().filter_map(of).collect()
}

/// `sp_exists_library`
fn library_exists(thd: &mut Thd, db: &str, name: &str) -> Result<bool, Reported> {
    let (dd_type, space) = routine_type(EnumSpType::Library);
    let request = MdlRequest::new(space, db, &lock_name(name), MdlType::Shared, MdlDuration::Transaction);
    MdlContext::acquire_lock(thd, &request)?;
    Ok(DictionaryClient::acquire_routine(thd, db, dd_type, name)?.is_some())
}

/// The reverse of `is_import_missing`: who may not use the library is not told that it is there.
fn may_import(thd: &mut Thd, db: &str, name: &str) -> Result<bool, Reported> {
    let may = may_access_routine(thd, EXECUTE_ACL, db.as_bytes(), name.as_bytes(), RoutineType::Library);
    Ok(may && library_exists(thd, db, name)?)
}

/// `find_dollar_quote`: one that the text does not have.
fn find_dollar_quote(language: &str, body: &[u8]) -> String {
    let is_in = |quote: &str| body.windows(quote.len()).any(|part| part == quote.as_bytes());
    let checksum = |i| format!("${}$", my_checksum(i, &body[..body.len().min(20)]));
    ["$$".to_owned(), format!("${language}$")]
        .into_iter()
        .chain((0..).map(checksum))
        .find(|quote| !is_in(quote))
        .expect("the text is finite")
}

/// `AS $$...$$`, of a program in another language.
fn append_external_body(out: &mut Vec<u8>, language: &str, body: &[u8]) {
    let quote = find_dollar_quote(language, body);
    for part in [b"AS ", quote.as_bytes(), body, quote.as_bytes()] {
        out.extend(part);
    }
}

fn name_of_new(p: &mut Printer, name: &str, (if_not_exists, db): (bool, Option<&str>)) {
    p.text(if if_not_exists { "IF NOT EXISTS " } else { "" });
    if let Some(db) = db {
        p.identifier(db.as_bytes());
        p.text(".");
    }
    p.identifier(name.as_bytes());
}

/// `create_library_string`
fn create_library_string(thd: &mut Thd, routine: &Routine, before_name: (bool, Option<&str>)) -> Vec<u8> {
    let caller_mode = std::mem::replace(&mut thd.variables.sql_mode, routine.sql_mode);
    let mut out = b"CREATE LIBRARY ".to_vec();
    let items = Items::default();
    let mut p = Printer::new(&items, thd, &mut out, 0);
    name_of_new(&mut p, &routine.name, before_name);
    p.text("\n");
    if !routine.comment.is_empty() {
        p.text("    COMMENT ");
        append_unescaped(p.out, routine.comment.as_bytes());
        p.text("\n");
    }
    p.text("    LANGUAGE ");
    p.text(&routine.external_language);
    p.text("\n");
    // A binary one is marked by this character set.
    if routine.client_collation_id == strings::my_charset_bin.number.into() {
        p.text("AS 0x");
        routine
            .definition
            .iter()
            .for_each(|byte| p.text(&format!("{byte:02X}")));
    } else {
        append_external_body(p.out, &routine.external_language, &routine.definition);
    }
    thd.variables.sql_mode = caller_mode;
    out
}

/// `append_definer`
pub fn append_definer(p: &mut Printer, definer: (&str, &str)) {
    p.text("DEFINER=");
    p.identifier(definer.0.as_bytes());
    p.text("@");
    p.identifier(definer.1.as_bytes());
    p.text(" ");
}

/// What the binary log repeats at the replica is made by who may do anything, unless `log_bin_trust_function_creators` is on.
pub fn check_trust_function_creators(thd: &mut Thd) -> Result<(), Reported> {
    let is_trusted = !GLOBAL.log_bin.get() || GLOBAL.log_bin_trust_function_creators.get();
    if is_trusted || thd.security_ctx.check_access(SUPER_ACL) {
        return Ok(());
    }
    Err(thd.my_error(ER_BINLOG_CREATE_ROUTINE_NEED_SUPER, &[]))
}

/// `append_unescaped`
pub fn append_unescaped(out: &mut Vec<u8>, value: &[u8]) {
    out.push(b'\'');
    for &c in value {
        match c {
            0 => out.extend(b"\\0"),
            b'\n' => out.extend(b"\\n"),
            b'\r' => out.extend(b"\\r"),
            b'\\' => out.extend(b"\\\\"),
            b'\'' => out.extend(b"''"),
            c => out.push(c),
        }
    }
    out.push(b'\'');
}

/// `create_string`: the statement that makes the program. Names are quoted as its `sql_mode` wants it. `before_name` stands before the name of the program.
fn create_string(
    thd: &mut Thd,
    type_: EnumSpType,
    routine: &Routine,
    chistics: &SpChistics,
    before_name: (bool, Option<&str>),
) -> Vec<u8> {
    let caller_mode = std::mem::replace(&mut thd.variables.sql_mode, routine.sql_mode);
    let mut out = b"CREATE ".to_vec();
    let items = Items::default();
    let mut p = Printer::new(&items, thd, &mut out, 0);
    append_definer(&mut p, (&routine.definer_user, &routine.definer_host));
    p.text(type_name(type_));
    p.text(" ");
    name_of_new(&mut p, &routine.name, before_name);
    p.text("(");
    p.out.extend(&routine.parameter_str);
    p.text(")");
    if type_ == EnumSpType::Function {
        p.text(" RETURNS ");
        p.text(&returns_type(&routine.parameters[0]));
    }
    p.text("\n");
    p.text(match chistics.daccess {
        Some(SpDataAccess::NoSql) => "    NO SQL\n",
        Some(SpDataAccess::ReadsSqlData) => "    READS SQL DATA\n",
        Some(SpDataAccess::ModifiesSqlData) => "    MODIFIES SQL DATA\n",
        _ => "",
    });
    if chistics.detistic == Some(true) {
        p.text("    DETERMINISTIC\n");
    }
    if chistics.suid == Some(false) {
        p.text("    SQL SECURITY INVOKER\n");
    }
    let is_sql = routine.external_language.is_empty() || routine.external_language.eq_ignore_ascii_case("SQL");
    if !is_sql {
        p.text("    LANGUAGE ");
        p.text(&routine.external_language);
        p.text("\n");
    }
    let imports = chistics.imported_libraries.as_deref().unwrap_or_default();
    for (i, import) in imports.iter().enumerate() {
        p.text(if i == 0 { "    USING (" } else { ", " });
        if let Some(db) = &import.name.db {
            p.identifier(db);
            p.text(".");
        }
        p.identifier(&import.name.name);
        if let Some(alias) = &import.alias {
            p.text(" AS ");
            p.identifier(alias);
        }
    }
    if !imports.is_empty() {
        p.text(")\n");
    }
    if let Some(comment) = &chistics.comment {
        p.text("    COMMENT ");
        append_unescaped(p.out, comment);
        p.text("\n");
    }
    match is_sql {
        true => p.out.extend(&routine.definition),
        false => append_external_body(p.out, &routine.external_language, &routine.definition),
    }
    thd.variables.sql_mode = caller_mode;
    for import in imports {
        let (db, name) = (import.name.db.as_deref().unwrap_or_default(), &import.name.name[..]);
        if !may_import(thd, &text(db), &text(name)).unwrap_or(false) {
            let args = [(&routine.name).into(), db.into(), name.into()];
            thd.push_warning(Severity::Warning, ER_LIBRARY_INVALID, &args);
        }
    }
    out
}

/// `sp_head::returns_type`
fn returns_type(result: &Parameter) -> String {
    let mut out = result.data_type_utf8.clone();
    let collation = CollationId(result.collation_id as u16).get();
    if let Some(cs) = collation.filter(|cs| *cs != strings::my_charset_bin && has_charset(&result.data_type_utf8)) {
        out += &format!(" CHARSET {}", cs.csname);
        if cs.state & strings::MY_CS_PRIMARY == 0 {
            out += &format!(" COLLATE {}", cs.m_coll_name);
        }
    }
    out
}

/// `Field::has_charset`, by the text of the type.
fn has_charset(data_type: &str) -> bool {
    [
        "char",
        "varchar",
        "tinytext",
        "text",
        "mediumtext",
        "longtext",
        "enum",
        "set",
    ]
    .iter()
    .any(|t| {
        data_type
            .strip_prefix(t)
            .is_some_and(|rest| !rest.starts_with(|c: char| c.is_ascii_lowercase()))
    })
}

/// `sp_show_create_routine`, `show_create_routine_from_dd_routine`
pub fn show_create_routine(command: Command, type_: EnumSpType, name: &SpName) -> Result<(), Reported> {
    let Command { thd, protocol, .. } = command;
    let db = database_of(thd, name)?;
    let name = text(&name.name);
    let (what, title) = match type_ {
        EnumSpType::Function => ("Function", "Create Function"),
        EnumSpType::Library => ("Library", "Create Library"),
        _ => ("Procedure", "Create Procedure"),
    };
    let Some(routine) = DictionaryClient::acquire_routine(thd, &db, routine_type(type_).0, &name)? else {
        return Err(thd.my_error(ER_SP_DOES_NOT_EXIST, &[type_name(type_).into(), (&name).into()]));
    };
    let definer = AuthId::new(routine.definer_user.as_str(), routine.definer_host.as_str());
    let full_access = has_full_view_routine_access(&thd.security_ctx, db.as_bytes(), &definer);
    if !full_access && !has_partial_view_routine_access(thd, db.as_bytes(), name.as_bytes(), acl_type(type_)) {
        return Err(thd.my_error(ER_SP_DOES_NOT_EXIST, &[type_name(type_).into(), (&name).into()]));
    }
    let source = match type_ {
        EnumSpType::Library => create_library_string(thd, &routine, (false, None)),
        _ => create_string(thd, type_, &routine, &chistics_of(&routine), (false, None)),
    };
    let source = full_access.then_some(source);
    let client = CollationId(routine.client_collation_id as u16).get();
    let collations = [
        routine.client_collation_id,
        routine.connection_collation_id,
        routine.schema_collation_id,
    ];
    crate::sql_show_program::show_create(
        thd,
        protocol,
        (what, title),
        routine.name.as_bytes(),
        routine.sql_mode,
        (source.as_deref(), client),
        (type_ != EnumSpType::Library).then_some(collations),
        None,
    )
}

// Calls.

/// A connection with nobody at the other end: a function or trigger sends nothing.
pub fn protocol_of_nobody(thd: &Thd) -> Protocol {
    Protocol::new(Net::new(None, thd.shared.clone()))
}

fn recursion_check(thd: &mut Thd, sp: &SpHead) -> Result<(), Reported> {
    let depth = match sp.type_ {
        EnumSpType::Procedure => thd.variables.max_sp_recursion_depth,
        _ => 0,
    };
    if u64::from(sp.invoked.get()) <= depth {
        return Ok(());
    }
    Err(match sp.type_ {
        EnumSpType::Procedure => thd.my_error(ER_SP_RECURSION_LIMIT, &[(depth as i32).into(), (&sp.name).into()]),
        _ => thd.my_error(ER_SP_NO_RECURSION, &[]),
    })
}

/// `Sql_cmd_call`
pub fn call(command: Command, name: &SpName, args: parser::Args) -> Result<(), Reported> {
    let Command {
        thd,
        protocol,
        text,
        param_list,
        params,
        only_prepare,
    } = command;
    let db = database_of(thd, name)?;
    let routine_name = self::text(&name.name);
    check_access_to(thd, EXECUTE_ACL, EnumSpType::Procedure, &db, &routine_name)?;
    let Some(sp) = sp_find_routine(thd, EnumSpType::Procedure, &db, &routine_name)? else {
        let qname = format!("{db}.{routine_name}");
        return Err(thd.my_error(ER_SP_DOES_NOT_EXIST, &["PROCEDURE".into(), (&qname).into()]));
    };
    let qname = sp.qname();
    let root = sp.program.contexts.root();
    if args.len() as u32 != root.context_var_count() {
        let args = [
            "PROCEDURE".into(),
            (&qname).into(),
            root.context_var_count().into(),
            (args.len() as u32).into(),
        ];
        return Err(thd.my_error(ER_SP_WRONG_NO_OF_ARGS, &args));
    }
    let new_is_read_only = item::SpFrame::of(thd).is_some_and(|frame| frame.new_is_read_only);
    let target = |arg: &parser::Expr| match &arg.kind {
        PtExprKind::SpLocal { offset, .. } => Argument::SpVariable(*offset),
        PtExprKind::UserVariable { name } => Argument::UserVariable(name.as_bytes().into()),
        PtExprKind::TriggerField { new_row: true, name } if !new_is_read_only => {
            Argument::TriggerField(name.as_bytes().into())
        }
        PtExprKind::Param { index } => Argument::Param(*index),
        _ => Argument::Expression,
    };
    let targets: Vec<Argument> = args.iter().map(target).collect();
    let rctx = if targets.is_empty() && only_prepare.is_none() {
        check_call(thd, &sp)?;
        SpRcontext::new(thd, &sp, None)
    } else {
        let (mut items, mut tables) = (Items::default(), OpenTables::default());
        let mut lex = Lex {
            text,
            param_positions: param_list,
            param_values: params,
            sql_command: Sqlcom::Call,
            ..Default::default()
        };
        let mut r = Resolver {
            thd: &mut *thd,
            items: &mut items,
            tables: &mut tables,
            lex: &mut lex,
        };
        let done = resolve_arguments(&mut r, &sp, args).and_then(|(block, items)| match only_prepare {
            Some(Some(id)) => sql_prepare::send_statement(&mut r, protocol, id, false).map(|()| None),
            Some(None) => Ok(None),
            None => eval_arguments(&mut r, &sp, block, &items, &targets).map(Some),
        });
        let done = crate::transaction::statement_ends(r.thd, done);
        close_thread_tables(r.thd, r.tables);
        release_locks(thd);
        match done? {
            Some(rctx) => rctx,
            None => return Ok(()),
        }
    };
    let frame = rctx.frame.clone();
    // More than its own result may come.
    let more_results = thd.server_status & SERVER_MORE_RESULTS_EXISTS;
    thd.server_status |= SERVER_MORE_RESULTS_EXISTS;
    let select_limit = std::mem::replace(&mut thd.variables.sql_select_limit, u64::MAX);
    let result = sp.execute_procedure(thd, protocol, rctx, &targets);
    thd.variables.sql_select_limit = select_limit;
    thd.server_status = thd.server_status & !SERVER_MORE_RESULTS_EXISTS | more_results;
    result?;
    sql_prepare::keep_out_params(thd, &sp, frame, &targets);
    let rows = thd.row_count_func.max(0) as u64;
    thd.my_ok(rows, 0, b"");
    Ok(())
}

/// Whether it may be called from here
fn check_call(thd: &mut Thd, sp: &Rc<SpHead>) -> Result<(), Reported> {
    recursion_check(thd, sp)?;
    if thd.in_sub_stmt != 0 {
        let place = match thd.in_sub_stmt & SUB_STMT_TRIGGER {
            0 => "function",
            _ => "trigger",
        };
        if let Some((code, arg)) = parser::not_allowed_in_function(sp.flags, place) {
            let arg: Vec<errors::Arg> = arg.map(Into::into).into_iter().collect();
            return Err(thd.my_error(code, &arg));
        }
    }
    Ok(())
}

/// `Sql_cmd_call::prepare_inner`: an argument without a type gets that of the parameter.
fn resolve_arguments(
    r: &mut Resolver,
    sp: &SpHead,
    args: parser::Args,
) -> Result<(item::QueryBlockId, Vec<ItemId>), Reported> {
    let block = r.new_top_level_query()?;
    let mut items: Vec<ItemId> = r.itemize_all(&mut ParseContext::new(block), args)?;
    open_tables(r)?;
    for (item, field) in items.iter_mut().zip(&sp.variables.fields) {
        r.fix_fields(item)?;
        r.check_cols(*item, 1)?;
        if r.items[*item].base.data_type == ::handler::FieldType::Invalid {
            let mut variable = item::ItemBase::default();
            variable.set_field_properties(field);
            r.items_context().propagate_type(*item, (&variable).into())?;
        }
    }
    sql_prepare::keep_types(r);
    Ok((block, items))
}

/// The first half of `sp_head::execute_procedure`: the arguments become the values of the parameters.
fn eval_arguments(
    r: &mut Resolver,
    sp: &Rc<SpHead>,
    block: item::QueryBlockId,
    items: &[ItemId],
    targets: &[Argument],
) -> Result<SpRcontext, Reported> {
    check_call(r.thd, sp)?;
    lock_tables(r)?;
    r.optimize_lone_subqueries(block)?;
    let rctx = SpRcontext::new(r.thd, sp, None);
    let root = sp.program.contexts.root();
    r.eval(|cx| {
        for (i, (&item, target)) in items.iter().zip(targets).enumerate() {
            let mode = root.variable(i).mode;
            if mode != SpVariableMode::In && matches!(target, Argument::Expression) {
                let qname = sp.qname();
                let args = [(i as i32 + 1).into(), (&qname).into()];
                return Err(cx.thd.my_error(ER_SP_NOT_VAR_ARG, &args));
            }
            if mode != SpVariableMode::Out {
                cx.sp_eval_expr(item, &rctx.frame.share.fields[i], &rctx.frame.variables)?;
            }
        }
        Ok(())
    })?;
    Ok(rctx)
}

/// Stored functions, for crate `item`.
pub struct Functions;

/// `Sub_statement_state`: what a function or trigger must not change for the statement that called it.
pub struct SubStatementState {
    option_bits: u64,
    check: CheckFields,
    strict: bool,
    is_ignore: bool,
    is_insert: bool,
    found_rows: (u64, u64),
    insert_ids: (u64, u64),
    truncated: u64,
    unsafe_rollback: bool,
    row_count: i64,
    start_time: u64,
    in_sub_stmt: u32,
    result_set_started: bool,
    savepoint_level: usize,
}

/// A trigger is among the programs that are running; below this bit `in_sub_stmt` counts them.
const SUB_STMT_TRIGGER: u32 = 1 << 16;

impl SubStatementState {
    /// `reset_sub_statement_state`
    pub fn reset(thd: &mut Thd, is_trigger: bool) -> SubStatementState {
        let in_sub_stmt = thd.in_sub_stmt;
        thd.in_sub_stmt = (in_sub_stmt + 1) | if is_trigger { SUB_STMT_TRIGGER } else { 0 };
        SubStatementState {
            option_bits: thd.variables.option_bits,
            check: std::mem::take(&mut thd.check_for_truncated_fields),
            strict: std::mem::take(&mut thd.strict_error_handler),
            is_ignore: std::mem::take(&mut thd.is_ignore),
            is_insert: std::mem::take(&mut thd.is_insert),
            found_rows: (std::mem::take(&mut thd.current_found_rows), thd.previous_found_rows),
            insert_ids: (
                thd.first_successful_insert_id_in_prev_stmt,
                std::mem::take(&mut thd.first_successful_insert_id_in_cur_stmt),
            ),
            truncated: std::mem::take(&mut thd.num_truncated_fields),
            unsafe_rollback: std::mem::take(&mut thd.cannot_safely_rollback_stmt),
            row_count: thd.row_count_func,
            start_time: thd.start_time,
            in_sub_stmt,
            result_set_started: std::mem::take(&mut thd.result_set_started),
            savepoint_level: thd.slot::<TransactionCtx>().enter_savepoint_level(),
        }
    }

    /// `restore_sub_statement_state`
    pub fn restore(self, thd: &mut Thd) {
        leave_savepoint_level(thd, self.savepoint_level);
        thd.in_sub_stmt = self.in_sub_stmt;
        thd.result_set_started = self.result_set_started;
        thd.variables.option_bits = self.option_bits;
        thd.check_for_truncated_fields = self.check;
        thd.strict_error_handler = self.strict;
        (thd.is_ignore, thd.is_insert) = (self.is_ignore, self.is_insert);
        (thd.current_found_rows, thd.previous_found_rows) = self.found_rows;
        thd.first_successful_insert_id_in_prev_stmt = self.insert_ids.0;
        thd.first_successful_insert_id_in_cur_stmt = self.insert_ids.1;
        thd.num_truncated_fields += self.truncated;
        thd.cannot_safely_rollback_stmt |= self.unsafe_rollback;
        thd.row_count_func = self.row_count;
        thd.start_time = self.start_time;
    }
}

/// `create_result_field`: a column of the type of the function's value with the name of the item.
fn result_named(thd: &mut Thd, sp: &SpHead, name: Option<&[u8]>) -> Result<Arc<::handler::TableShare>, Reported> {
    let mut result = sp.result.borrow_mut();
    let result = result.as_mut().expect("it is a function");
    let name = name.map_or_else(|| sp.name.clone(), text);
    if result.fields[0].field_name != name {
        let returns = sp.returns.as_ref().expect("it is a function");
        let field = create_field(thd, &name, returns)?;
        *result = query::share_of_columns(thd, &[field])?;
    }
    Ok(result.clone())
}

fn function(thd: &mut Thd, db: &[u8], name: &[u8]) -> Result<Rc<SpHead>, Reported> {
    let (db, name) = (text(db), text(name));
    match sp_find_routine(thd, EnumSpType::Function, &db, &name)? {
        Some(sp) => Ok(sp),
        None => {
            let qname = format!("{db}.{name}");
            // `my_missing_function_error`: a space may stand before the parenthesis of a function of the server.
            Err(match parser::is_lex_native_function(name.as_bytes()) {
                true => thd.my_error(ER_FUNC_INEXISTENT_NAME_COLLISION, &[(&qname).into()]),
                false => thd.my_error(ER_SP_DOES_NOT_EXIST, &["FUNCTION".into(), (&qname).into()]),
            })
        }
    }
}

impl StoredFunctions for Functions {
    fn find(
        &self,
        thd: &mut Thd,
        db: &[u8],
        name: &[u8],
        item_name: Option<&[u8]>,
    ) -> Result<FunctionDefinition, Reported> {
        check_routine_access(thd, EXECUTE_ACL, db, name, RoutineType::Function)?;
        let sp = function(thd, db, name)?;
        Ok(FunctionDefinition {
            result: result_named(thd, &sp, item_name)?,
            is_deterministic: sp.chistics.detistic == Some(true),
            param_count: sp.program.contexts.root().context_var_count(),
            qname: sp.qname(),
        })
    }

    fn execute(
        &self,
        cx: &mut EvalContext,
        db: &[u8],
        name: &[u8],
        args: &[ItemId],
        result: (&Field, &RefCell<Record>),
    ) -> Result<(), Reported> {
        let sp = function(cx.thd, db, name)?;
        recursion_check(cx.thd, &sp)?;
        let rctx = SpRcontext::new(cx.thd, &sp, None);
        sp.eval_function_arguments(cx, &rctx, args)?;
        let state = SubStatementState::reset(cx.thd, false);
        let done = sp.execute_function(cx.thd, rctx, result);
        state.restore(cx.thd);
        done
    }
}
