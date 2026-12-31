// Copyright (c) 2002, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4: sql/sp.cc, sql/sp_cache.cc, sql/sql_call.cc, sql/dd/dd_routine.cc, sql/sql_parse.cc (CREATE, ALTER, DROP PROCEDURE
// and FUNCTION).

//! Procedures and functions in the dictionary and in the cache of a session, and their calls.

use crate::mdl::{MdlContext, MdlDuration, MdlRequest, MdlType, Namespace};
use crate::sp_check::check_program;
use crate::sp_head::{Argument, CreationCtx, SpHead, release_locks};
use crate::sp_rcontext::SpRcontext;
use crate::sql_alter::field_type;
use crate::sql_parse::Command;
use crate::sql_table::prepare_sp_create_field;
use crate::table::check_and_convert_db_name;
use crate::thread_tables::{close_thread_tables, lock_tables, open_tables};
use ::handler::{CreateField, Field, HiddenType, Record};
use dd::{
    Column, DictionaryClient, EnumParameterMode, EnumRoutineType, EnumSecurityType, EnumSqlDataAccess, Kind, Parameter,
    Routine,
};
use errors::*;
use item::item_func_sp::{FunctionDefinition, StoredFunctions};
use item::{EvalContext, ItemId, Items, OpenTables, Printer};
use parser::{
    AlterRoutine, CreateRoutine, EnumSpType, GrammarSelector, LexUser, PtExprKind, SpChistics, SpCode, SpDataAccess,
    SpName, SpType, SpVariableMode, Statement,
};
use protocol::{Net, Protocol};
use query::{Lex, ParseContext, Resolver, parse_sql, parser_options};
use session::charset::CollationId;
use session::{CheckFields, GLOBAL, Reported, SERVER_MORE_RESULTS_EXISTS, Severity, Slot, Sqlcom, Thd};
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use strings::{SqlString, my_charset_utf8mb3_general_ci as system_charset_info};

/// `MYSQL_STORED_ROUTINE_COMMENT_LENGTH`
const COMMENT_LENGTH: usize = 65535;

/// `SP_TYPE_STRING`
pub fn type_name(type_: EnumSpType) -> &'static str {
    match type_ {
        EnumSpType::Function => "FUNCTION",
        EnumSpType::Procedure => "PROCEDURE",
        EnumSpType::Trigger => "TRIGGER",
        EnumSpType::Event => "EVENT",
    }
}

fn routine_type(type_: EnumSpType) -> (EnumRoutineType, Namespace) {
    match type_ {
        EnumSpType::Function => (EnumRoutineType::Function, Namespace::Function),
        _ => (EnumRoutineType::Procedure, Namespace::Procedure),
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

/// The database of a name, which is the current one where none is given (`LEX::copy_db_to`).
fn database_of(thd: &mut Thd, name: &SpName) -> Result<String, Reported> {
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
    let source = create_string(thd, type_, routine, &chistics);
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
    // `Silence_deprecated_warning`: it warned when it was made.
    let conditions = std::mem::take(&mut thd.da().conditions);
    let counts = thd.da().counts;
    let parsed = parse_sql(thd, source, &options);
    if parsed.is_ok() {
        thd.da().conditions = conditions;
        thd.da().counts = counts;
    }
    let parsed = parsed?.0;
    let cpp: Arc<[u8]> = parsed.cpp.text(source).into();
    let raw: Arc<[u8]> = source.into();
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
) -> Result<SpHead, Reported> {
    let SpCode::Sql(program) = body.code else {
        return Err(thd.my_error(ER_LANGUAGE_COMPONENT_NOT_AVAILABLE, &[]));
    };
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
        result,
        states,
        invoked: Cell::new(0),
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
) -> Result<SpHead, Reported> {
    let (type_, chistics) = (EnumSpType::Trigger, SpChistics::default());
    new_sp_head(thd, type_, db, name, chistics, body, None, texts, creation_ctx, definer)
}

/// `Create_field::init` and `prepare_sp_create_field` of a variable, a parameter, or the value of a function.
fn create_field(thd: &mut Thd, name: &str, type_: &SpType) -> Result<CreateField, Reported> {
    let t = &type_.type_;
    let database = thd.variables.collation_database.get();
    let string = |s: &parser::PtString| SqlString::from_bytes(&s.str, s.charset);
    let charset = type_.collation.or(t.charset).or(database);
    let mut field = CreateField::init(
        thd,
        "",
        field_type(t.field_type),
        t.length.as_deref(),
        t.dec.as_deref(),
        t.type_flags,
        None,
        false,
        false,
        b"",
        None,
        t.interval_list.iter().map(string).collect(),
        charset,
        type_.collation.is_some(),
        crate::sql_alter::geometry_type(t.uint_geom_type),
        None,
        None,
        None,
        None,
        HiddenType::Visible,
        false,
    )?;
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
            let ctx = &thd.security_ctx;
            (text(&ctx.priv_user), text(&ctx.priv_host))
        }
    }
}

/// `is_invalid_string`: the first wrong bytes of a text that is no `utf8mb3`, for a message.
pub fn invalid_part(value: &[u8]) -> Option<Vec<u8>> {
    let (good, wrong) = system_charset_info.well_formed_len(value, usize::MAX);
    (wrong || good < value.len()).then(|| strings::convert_to_printable(64, &value[good..], strings::my_charset_bin, 6))
}

fn check_comment(thd: &mut Thd, what: &str, qname: &str, comment: &[u8]) -> Result<(), Reported> {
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
    let definer = definer_of(thd, create.definer.as_deref());
    let params_text = cpp[create.params_text.range()].to_vec();
    let is_sql = matches!(create.body.code, SpCode::Sql(_));
    let (body, body_utf8) = (create.body.body.clone(), create.body.body_utf8.clone());
    let chistics = (*create.chistics).clone();
    let ctx = CreationCtx::of(thd);
    if !is_sql {
        thd.push_warning(Severity::Warning, ER_LANGUAGE_COMPONENT_NOT_AVAILABLE, &[]);
        return Err(thd.my_error(ER_NOT_SUPPORTED_YET, &["a stored program in another language".into()]));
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
    )?;
    check_program(thd, &sp)?;
    if chistics.imported_libraries.as_ref().is_some_and(|l| !l.is_empty()) {
        let language = chistics.language.as_deref().unwrap_or(b"SQL").to_vec();
        return Err(thd.my_error(ER_LIBRARIES_NOT_SUPPORTED, &[(&language[..]).into()]));
    }
    if lock_object_name(thd, type_, &db, &name).is_err() {
        return Err(thd.my_error(ER_SP_STORE_FAILED, &[type_name(type_).into(), (&name).into()]));
    }
    if DictionaryClient::acquire_routine(thd, &db, routine_type(type_).0, &name)?.is_some() {
        let args = [type_name(type_).into(), (&name).into()];
        if create.if_not_exists {
            thd.push_warning(Severity::Note, ER_SP_ALREADY_EXISTS, &args);
            thd.my_ok(0, 0, b"");
            return Ok(());
        }
        return Err(thd.my_error(ER_SP_ALREADY_EXISTS, &args));
    }
    if type_ == EnumSpType::Function
        && GLOBAL.log_bin.get()
        && !GLOBAL.log_bin_trust_function_creators.get()
        && chistics.detistic != Some(true)
        && !matches!(chistics.daccess, Some(SpDataAccess::NoSql | SpDataAccess::ReadsSqlData))
    {
        return Err(thd.my_error(ER_BINLOG_UNSAFE_ROUTINE, &[]));
    }
    if let Some(wrong) = invalid_part(&body_utf8) {
        let csname = system_charset_info.csname;
        let args = [
            "stored routine".into(),
            (&db).into(),
            (&name).into(),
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
    let database = dd::dd_schema::get_default_db_collation(thd, &schema)?;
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
        parameter.ordinal_position = i as u32 + (type_ != EnumSpType::Function) as u32;
    }
    let language = chistics.language.as_deref().unwrap_or(b"SQL").to_ascii_uppercase();
    let routine = Routine {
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
        external_language: text(&language),
        parameters,
        client_collation_id: ctx.client.0.into(),
        connection_collation_id: ctx.connection.0.into(),
        schema_collation_id: database.number.into(),
        schema_id: schema.id,
        ..Routine::default()
    };
    DictionaryClient::store(thd, Arc::new(routine))?;
    DictionaryClient::commit_modified_objects(thd)?;
    sp_cache_invalidate();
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
    let mut routine = (*routine).clone();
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
    if let Some(comment) = &chistics.comment {
        routine.comment = text(comment);
    }
    DictionaryClient::update(thd, Arc::new(routine));
    DictionaryClient::commit_modified_objects(thd)?;
    sp_cache_invalidate();
    thd.my_ok(0, 0, b"");
    Ok(())
}

/// `SQLCOM_DROP_PROCEDURE`, `sp_drop_routine`
pub fn drop_routine(thd: &mut Thd, type_: EnumSpType, if_exists: bool, name: &SpName) -> Result<(), Reported> {
    let what = type_name(type_);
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
    lock_object_name(thd, type_, &db, &name)?;
    let Some(routine) = DictionaryClient::acquire_routine(thd, &db, routine_type(type_).0, &name)? else {
        let qname = format!("{db}.{name}");
        let args = [what.into(), (&qname).into()];
        if if_exists {
            thd.push_warning(Severity::Note, ER_SP_DOES_NOT_EXIST, &args);
            thd.my_ok(0, 0, b"");
            return Ok(());
        }
        return Err(thd.my_error(ER_SP_DOES_NOT_EXIST, &args));
    };
    DictionaryClient::drop(thd, Kind::Routine, routine.id);
    DictionaryClient::commit_modified_objects(thd)?;
    sp_cache_invalidate();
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
        imported_libraries: None,
    }
}

/// `append_definer`
pub fn append_definer(p: &mut Printer, definer: (&str, &str)) {
    p.text("DEFINER=");
    p.identifier(definer.0.as_bytes());
    p.text("@");
    p.identifier(definer.1.as_bytes());
    p.text(" ");
}

/// `append_unescaped`
fn append_unescaped(out: &mut Vec<u8>, value: &[u8]) {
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

/// `create_string`: the statement that makes the program. Names are quoted as its `sql_mode` wants it.
fn create_string(thd: &mut Thd, type_: EnumSpType, routine: &Routine, chistics: &SpChistics) -> Vec<u8> {
    let caller_mode = std::mem::replace(&mut thd.variables.sql_mode, routine.sql_mode);
    let mut out = b"CREATE ".to_vec();
    let items = Items::default();
    let mut p = Printer::new(&items, thd, &mut out, 0);
    append_definer(&mut p, (&routine.definer_user, &routine.definer_host));
    p.text(type_name(type_));
    p.text(" ");
    p.identifier(routine.name.as_bytes());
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
    if let Some(comment) = &chistics.comment {
        p.text("    COMMENT ");
        append_unescaped(p.out, comment);
        p.text("\n");
    }
    p.out.extend(&routine.definition);
    thd.variables.sql_mode = caller_mode;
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
        _ => ("Procedure", "Create Procedure"),
    };
    let Some(routine) = DictionaryClient::acquire_routine(thd, &db, routine_type(type_).0, &name)? else {
        return Err(thd.my_error(ER_SP_DOES_NOT_EXIST, &[type_name(type_).into(), (&name).into()]));
    };
    let source = create_string(thd, type_, &routine, &chistics_of(&routine));
    let client = CollationId(routine.client_collation_id as u16).get();
    crate::sql_show_program::show_create(
        thd,
        protocol,
        (what, title),
        routine.name.as_bytes(),
        routine.sql_mode,
        (&source, client),
        [
            routine.client_collation_id,
            routine.connection_collation_id,
            routine.schema_collation_id,
        ],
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
        thd, protocol, text, ..
    } = command;
    let db = database_of(thd, name)?;
    let routine_name = self::text(&name.name);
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
    let mut targets = Vec::new();
    for (i, arg) in args.iter().enumerate() {
        let target = match &arg.kind {
            PtExprKind::SpLocal { offset, .. } => Argument::SpVariable(*offset),
            PtExprKind::UserVariable { name } => Argument::UserVariable(name.as_bytes().into()),
            PtExprKind::TriggerField { new_row: true, name } => Argument::TriggerField(name.as_bytes().into()),
            _ => Argument::Expression,
        };
        if root.variable(i).mode != SpVariableMode::In && matches!(target, Argument::Expression) {
            let args = [(i as i32 + 1).into(), (&qname).into()];
            return Err(thd.my_error(ER_SP_NOT_VAR_ARG, &args));
        }
        targets.push(target);
    }
    recursion_check(thd, &sp)?;
    let rctx = SpRcontext::new(thd, &sp, None);
    if !targets.is_empty() {
        let (mut items, mut tables) = (Items::default(), OpenTables::default());
        let mut lex = Lex {
            text,
            yacc_lock_type: ::handler::ThrLockType::ReadDefault,
            sql_command: Sqlcom::Call,
            ..Default::default()
        };
        let mut r = Resolver {
            thd: &mut *thd,
            items: &mut items,
            tables: &mut tables,
            lex: &mut lex,
        };
        let done = eval_arguments(&mut r, &sp, &rctx, args);
        let done = crate::transaction::statement_ends(r.thd, done);
        close_thread_tables(r.thd, r.tables);
        release_locks(thd);
        done?;
    }
    // More than its own result may come.
    let more_results = thd.server_status & SERVER_MORE_RESULTS_EXISTS;
    thd.server_status |= SERVER_MORE_RESULTS_EXISTS;
    let select_limit = std::mem::replace(&mut thd.variables.sql_select_limit, u64::MAX);
    let result = sp.execute_procedure(thd, protocol, rctx, &targets);
    thd.variables.sql_select_limit = select_limit;
    thd.server_status = thd.server_status & !SERVER_MORE_RESULTS_EXISTS | more_results;
    result?;
    let rows = thd.row_count_func.max(0) as u64;
    thd.my_ok(rows, 0, b"");
    Ok(())
}

/// The first half of `sp_head::execute_procedure`: the arguments become the values of the parameters.
fn eval_arguments(r: &mut Resolver, sp: &SpHead, rctx: &SpRcontext, args: parser::Args) -> Result<(), Reported> {
    let block = r.new_top_level_query()?;
    let mut items: Vec<ItemId> = r.itemize_all(&mut ParseContext::new(block), args)?;
    open_tables(r)?;
    for item in &mut items {
        r.fix_fields(item)?;
        r.check_cols(*item, 1)?;
        if r.items[*item].base.data_type == ::handler::FieldType::Invalid {
            r.items_context()
                .propagate_default_type(*item, ::handler::FieldType::Varchar)?;
        }
    }
    lock_tables(r)?;
    for query in r.lex[block].inner_query_expressions.clone() {
        if !r.lex[query].optimized {
            r.optimize_expression(query)?;
        }
    }
    let root = sp.program.contexts.root();
    r.eval(|cx| {
        for (i, &item) in items.iter().enumerate() {
            if root.variable(i).mode != SpVariableMode::Out {
                cx.sp_eval_expr(item, &rctx.frame.share.fields[i], &rctx.frame.variables)?;
            }
        }
        Ok(())
    })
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
}

impl SubStatementState {
    /// `reset_sub_statement_state`
    pub fn reset(thd: &mut Thd) -> SubStatementState {
        thd.in_sub_stmt += 1;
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
        }
    }

    /// `restore_sub_statement_state`
    pub fn restore(self, thd: &mut Thd) {
        thd.in_sub_stmt -= 1;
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
    fn find(&self, thd: &mut Thd, db: &[u8], name: &[u8]) -> Result<FunctionDefinition, Reported> {
        let sp = function(thd, db, name)?;
        Ok(FunctionDefinition {
            result: sp.result.clone().expect("it is a function"),
            is_deterministic: sp.chistics.detistic == Some(true),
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
        let state = SubStatementState::reset(cx.thd);
        let done = sp.execute_function(cx.thd, rctx, result);
        state.restore(cx.thd);
        done
    }
}
