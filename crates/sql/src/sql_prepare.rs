// Copyright (c) 2002, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/sql_prepare.cc.

//! Prepared statements: PREPARE, EXECUTE, DEALLOCATE PREPARE, and COM_STMT_….
//!
//! A statement is kept as its text. PREPARE resolves it once, for its errors and for what the client is told of its columns; each execution
//! parses and resolves it anew with the values at hand, which is what MySQL calls a re-prepare. So a change of the tables needs no check, and
//! a parameter has the type of its value.

use crate::mdl::MdlContext;
use crate::query_logger::general_log_write;
use crate::query_text::{StatementStart, with_params};
use crate::sp_head::{Argument, SpHead, set_user_variable, variable_value};
use crate::sql_cursor::{self, CursorWish};
use crate::sql_parse::{Command, command_of, explain_statement, mysql_execute_command, text_for_display};
use crate::sql_select;
use crate::sql_show;
use errors::*;
use handler::{FieldType, ItemResult, Table};
use item::item_func_var::UserVars;
use item::{CachedValue, EvalContext, Item, ItemBase, ItemId, ItemKind, Items, NoServices, OpenTables, SpFrame};
use mysys::my_time::{MysqlTime, TimestampType, check_datetime_range};
use parser::{
    CreateTableDefinition, Explainable, Parsed, ParserOptions, PrepareSrc, PtCreateTableStmt, PtShow, SpVariableMode,
    Statement, ViewCreateMode,
};
use protocol::mysql_com::{CLIENT_PS_MULTI_RESULTS, CURSOR_TYPE_READ_ONLY};
use protocol::{Protocol, PsParam, SEND_EOF, SEND_NUM_ROWS, SendField, StmtExecute, StmtParam, make_send_field};
use query::{ParamValue, Resolver, parse_sql, parser_options, same_name};
use session::status_vars::com_index;
use session::{
    EnumServerCommand, GLOBAL, InternalErrorHandler, Reported, SERVER_MORE_RESULTS_EXISTS, SERVER_PS_OUT_PARAMS,
};
use session::{Severity, Slot, SqlCondition, Thd};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering::Relaxed};
use strings::{CharsetInfo, SqlString};

/// `Prepared_statement`
struct PreparedStatement {
    /// `m_display_query_string`: `text` without its passwords
    shown: Arc<[u8]>,
    id: u32,
    /// `None`: it was made by COM_STMT_PREPARE.
    name: Option<Box<[u8]>>,
    text: Arc<[u8]>,
    /// How the session read texts when it was prepared.
    options: ParserOptions<'static>,
    db: Option<Arc<[u8]>>,
    params: Vec<StmtParam>,
    long_data: Vec<Vec<u8>>,
    /// The types that resolving gave the parameters.
    types: Vec<ParamType>,
    in_use: bool,
    /// The rows that COM_STMT_FETCH has not sent yet
    cursor: Option<Box<Table>>,
    psi: PreparedPsi,
    digest: Option<Arc<psi::Digest>>,
}

/// What resolving made of an `Item_param`.
#[derive(Clone)]
struct ParamType {
    base: ItemBase,
    /// `m_type_pinned`: LIMIT and its like take nothing but a number of this type.
    pinned: bool,
    /// `m_type_inherited`: any value does, since a cast follows.
    inherited: bool,
    /// A column of a new table gets this type.
    makes_column: bool,
}

/// The text and digest of PREPARE, EXECUTE and DEALLOCATE are those of the statement that they are about, behind the first word of their own.
fn show_inner_statement(thd: &mut Thd, text: &Arc<[u8]>, inner: Option<&Arc<psi::Digest>>) {
    const TOKEN: usize = 2;
    thd.set_query_for_display(text);
    if let (Some(inner), Some(locker)) = (inner, thd.statement_psi_locker())
        && let Some(own) = locker.digest()
    {
        let tokens = [&own.tokens[..TOKEN.min(own.tokens.len())], &inner.tokens].concat();
        locker.set_digest(Arc::new(psi::Digest { tokens, cs: inner.cs }));
    }
}

/// The statement behind PREPARE and EXECUTE in the general log, beside these themselves. What a stored program does is not logged.
fn log_inner_statement(thd: &mut Thd, command: EnumServerCommand, text: &[u8]) {
    if thd.sp_runtime_ctx.is_none() {
        general_log_write(thd, command, text);
    }
}

/// `m_prepared_stmt`, which goes with the statement
struct PreparedPsi(Option<Arc<psi::PreparedStmt>>);

impl Drop for PreparedPsi {
    fn drop(&mut self) {
        if let Some(stmt) = &self.0 {
            stmt.destroy();
        }
    }
}

/// `Prepared_statement_map`
#[derive(Default)]
pub struct PreparedStatements {
    statements: Vec<PreparedStatement>,
    last_id: u32,
    /// Those of the statement that was resolved last.
    types: Vec<ParamType>,
    /// Of a CALL that has just ended
    out_params: Option<OutParams>,
}

/// `Item_param::m_out_param_info` and the values: what a procedure gives back where the statement has a `?`.
struct OutParams {
    frame: Rc<SpFrame>,
    sp: Rc<SpHead>,
    /// The number of the `?`, and that of the variable
    params: Vec<(usize, usize)>,
}

/// Keeps them until the statement has ended.
pub fn keep_out_params(thd: &mut Thd, sp: &Rc<SpHead>, frame: Rc<SpFrame>, args: &[Argument]) {
    let root = sp.program.contexts.root();
    let params: Vec<(usize, usize)> = args
        .iter()
        .enumerate()
        .filter_map(|(i, arg)| match arg {
            Argument::Param(index) if root.variable(i).mode != SpVariableMode::In => Some((*index as usize, i)),
            _ => None,
        })
        .collect();
    if !params.is_empty() {
        let sp = sp.clone();
        thd.slot::<PreparedStatements>().out_params = Some(OutParams { frame, sp, params });
    }
}

impl OutParams {
    /// `Protocol_text::send_parameters`: they go to the variables after USING.
    fn store(self, thd: &mut Thd, names: &[parser::LexString]) -> Result<(), Reported> {
        for (index, variable) in self.params {
            let saved = thd.sp_runtime_ctx.replace(self.frame.clone());
            let value = variable_value(thd, variable as u32);
            thd.sp_runtime_ctx = saved;
            set_user_variable(thd, &names[index], value?)?;
        }
        Ok(())
    }

    /// `Protocol_binary::send_parameters`: a result set of one row
    fn send(self, thd: &mut Thd, protocol: &mut Protocol) -> Result<(), Reported> {
        if !protocol.has_client_capability(CLIENT_PS_MULTI_RESULTS) {
            return Ok(());
        }
        const FLAGS: u32 = SERVER_PS_OUT_PARAMS | SERVER_MORE_RESULTS_EXISTS;
        let fields = || self.params.iter().map(|&(_, i)| &self.frame.share.fields[i]);
        let columns: Vec<_> = fields()
            .map(|field| {
                let field_info = SendField {
                    db_name: self.sp.db.as_bytes(),
                    table_name: self.sp.name.as_bytes(),
                    org_table_name: self.sp.name.as_bytes(),
                    ..make_send_field(field)
                };
                (field_info, strings::my_charset_bin)
            })
            .collect();
        thd.server_status |= FLAGS;
        protocol.send_result_metadata(thd, columns.into_iter(), SEND_NUM_ROWS | SEND_EOF)?;
        // `Item_param::set_value` takes the bytes of a text without its character set.
        protocol.convert_nothing();
        protocol.start_row();
        for field in fields() {
            protocol.store_field(thd, field, &self.frame.variables.borrow())?;
        }
        protocol.end_row(thd)?;
        thd.server_status &= !FLAGS;
        protocol.end_out_params(thd)
    }
}

impl Slot for PreparedStatements {}

/// `prepared_stmt_count`: of all sessions.
static PREPARED_STMT_COUNT: AtomicU32 = AtomicU32::new(0);

/// `Prepared_stmt_count`
pub fn prepared_stmt_count() -> u32 {
    PREPARED_STMT_COUNT.load(Relaxed)
}

impl PreparedStatements {
    fn by_id(&mut self, id: u32) -> Option<&mut PreparedStatement> {
        self.statements.iter_mut().find(|s| s.id == id)
    }

    fn position(&self, name: &[u8]) -> Option<usize> {
        let same = |s: &PreparedStatement| s.name.as_deref().is_some_and(|n| same_name(n, name));
        self.statements.iter().position(same)
    }
}

/// `Prepared_statement::close_cursor`
fn close_cursor(thd: &mut Thd, place: usize) {
    let mut cursor = thd.slot::<PreparedStatements>().statements[place].cursor.take();
    sql_cursor::close(thd, &mut cursor);
}

/// `Prepared_statement::deallocate`
fn remove(thd: &mut Thd, place: usize) {
    close_cursor(thd, place);
    thd.slot::<PreparedStatements>().statements.remove(place);
    PREPARED_STMT_COUNT.fetch_sub(1, Relaxed);
}

/// `Prepared_statement_map::reset`: the session ends, or begins anew.
pub fn clear(thd: &mut Thd) {
    while let Some(last) = thd.slot::<PreparedStatements>().statements.len().checked_sub(1) {
        remove(thd, last);
    }
}

fn count_com(thd: &Thd, index: usize) {
    thd.shared.status.com[index].add(1);
}

/// `are_dynamic_parameters_allowed`; the text of a stored program is refused for itself.
fn are_dynamic_parameters_allowed(statement: &Statement) -> bool {
    matches!(
        statement,
        Statement::Select(_)
            | Statement::Do(_)
            | Statement::Insert(_)
            | Statement::Update(_)
            | Statement::Delete(_)
            | Statement::Call { .. }
            | Statement::Explain(_)
            | Statement::Show(_)
            | Statement::Set(_)
            | Statement::CreateTable(_)
            | Statement::CreateRoutine(_)
            | Statement::CreateTrigger(_)
    )
}

/// Whether PREPARE takes the statement (`prepare_query`).
fn is_preparable(statement: &Statement) -> bool {
    match statement {
        Statement::CreateTable(create) => !create.is_transactional(),
        Statement::Show(show) => !matches!(
            **show,
            PtShow::Warnings { .. } | PtShow::Errors { .. } | PtShow::CountWarnings | PtShow::CountErrors
        ),
        Statement::Prepare { .. }
        | Statement::Execute { .. }
        | Statement::DeallocatePrepare { .. }
        | Statement::Begin { .. }
        | Statement::Savepoint(_)
        | Statement::RollbackToSavepoint(_)
        | Statement::ReleaseSavepoint(_)
        | Statement::Xa(_)
        | Statement::LockTables(_)
        | Statement::UnlockTables
        | Statement::LockInstance
        | Statement::UnlockInstance
        | Statement::LoadTable(_)
        | Statement::Handler(_)
        | Statement::ChangeDb { .. }
        | Statement::Help { .. }
        | Statement::Shutdown
        | Statement::RestartServer
        | Statement::Clone(_)
        | Statement::ImportTable { .. }
        | Statement::InstallComponent { .. }
        | Statement::UninstallComponent { .. }
        | Statement::PurgeTo { .. }
        | Statement::PurgeBefore(_)
        | Statement::BinlogBase64Event { .. }
        | Statement::ResetPersist { .. }
        | Statement::Signal(_)
        | Statement::GetDiagnostics(_)
        | Statement::CreateRoutine(_)
        | Statement::AlterRoutine(_)
        | Statement::DropRoutine { .. }
        | Statement::CreateTrigger(_)
        | Statement::DropTrigger { .. }
        | Statement::CheckTable { .. }
        | Statement::AlterDatabase { .. }
        | Statement::CreateServer(_)
        | Statement::AlterServer(_)
        | Statement::DropServer { .. } => false,
        Statement::CreateView(view) => view.mode != ViewCreateMode::Alter,
        _ => true,
    }
}

/// `alloc_query`: without blanks around it, and without semicolons at the end
fn alloc_query(text: &[u8]) -> Arc<[u8]> {
    let space = |c: &u8| c.is_ascii_whitespace() || *c == 0x0B;
    let start = text.iter().position(|c| !space(c)).unwrap_or(text.len());
    let end = text.iter().rposition(|c| !space(c) && *c != b';').map_or(0, |i| i + 1);
    text[start..end.max(start)].into()
}

/// `Prepared_statement::prepare`: gives the number of the statement. `protocol`: the client is told of it.
fn prepare(
    thd: &mut Thd,
    protocol: &mut Protocol,
    name: Option<Box<[u8]>>,
    text: Arc<[u8]>,
    is_command: bool,
) -> Result<u32, Reported> {
    count_com(thd, const { com_index("stmt_prepare") });
    let text = alloc_query(&text);
    let max = GLOBAL.max_prepared_stmt_count.get();
    if u64::from(prepared_stmt_count()) >= max {
        return Err(thd.my_error(ER_MAX_PREPARED_STMT_COUNT_REACHED, &[max.into()]));
    }
    let options = ParserOptions {
        prepare: true,
        multi_statements: false,
        ..parser_options(thd)?
    };
    let digest = crate::sql_parse::wants_digest(thd);
    let (parsed, _) = parse_sql(thd, &text, &ParserOptions { digest, ..options })?;
    let rewritten = text_for_display(thd, &parsed);
    let shown = rewritten.clone().unwrap_or_else(|| text.clone());
    if is_command {
        thd.rewritten_query = rewritten;
    }
    let digest = match is_command {
        true => {
            thd.set_query_for_display(&shown);
            crate::sql_parse::set_digest(thd, &parsed)
        }
        false => {
            let inner = crate::sql_parse::digest_of(thd, &parsed);
            show_inner_statement(thd, &shown, inner.as_ref());
            inner
        }
    };
    let count = parsed.param_list.len();
    if count > usize::from(u16::MAX) {
        return Err(thd.my_error(ER_PS_MANY_PARAM, &[]));
    }
    if matches!(parsed.statement, Statement::Empty) {
        return Err(thd.my_error(ER_EMPTY_QUERY, &[]));
    }
    check_table_definition(thd, &text, &parsed)?;
    if count > 0 && !are_dynamic_parameters_allowed(&parsed.statement) {
        let error = match parsed.statement {
            Statement::CreateView(_) => ER_VIEW_SELECT_VARIABLE,
            _ => ER_NON_DML_DYNAMIC_PARAMETERS,
        };
        return Err(thd.my_error(error, &[]));
    }
    if !is_preparable(&parsed.statement) {
        return Err(thd.my_error(ER_UNSUPPORTED_PS, &[]));
    }
    if let Statement::Event(event) = &parsed.statement {
        crate::events::check_schedule(thd, parsed.cpp.text(&text).into(), event)?;
    }
    let id = {
        let all = thd.slot::<PreparedStatements>();
        all.last_id += 1;
        all.last_id
    };
    prepare_query(thd, protocol, &text, parsed, is_command.then_some(id))?;
    let param = StmtParam {
        field_type: FieldType::Invalid,
        long_data: false,
    };
    let db = thd.db().cloned();
    let psi = PreparedPsi(psi::create_prepared_stmt(
        thd.statement_psi_locker(),
        id.into(),
        name.as_deref(),
        &shown,
    ));
    log_inner_statement(thd, EnumServerCommand::StmtPrepare, &shown);
    let types = std::mem::take(&mut thd.slot::<PreparedStatements>().types);
    thd.slot::<PreparedStatements>().statements.push(PreparedStatement {
        id,
        name,
        psi,
        digest,
        shown,
        text,
        options,
        db,
        params: vec![param; count],
        long_data: vec![Vec::new(); count],
        types,
        in_use: false,
        cursor: None,
    });
    PREPARED_STMT_COUNT.fetch_add(1, Relaxed);
    Ok(id)
}

/// What MySQL finds in the definition of a table while it parses
fn check_table_definition(thd: &mut Thd, text: &[u8], parsed: &Parsed) -> Result<(), Reported> {
    match &parsed.statement {
        Statement::CreateTable(create) => {
            crate::sql_table::check_create_table(thd, &parsed.cpp.text(text), (**create).clone())
        }
        Statement::AlterTable(alter) => {
            crate::sql_table::check_alter_table(thd, &parsed.cpp.text(text), (**alter).clone())
        }
        _ => Ok(()),
    }
}

/// `prepare_query`: resolves a statement on rows. `answer`: the number that the client gets with the description.
fn prepare_query(
    thd: &mut Thd,
    protocol: &mut Protocol,
    text: &[u8],
    parsed: Parsed,
    answer: Option<u32>,
) -> Result<(), Reported> {
    let count = parsed.param_list.len() as u16;
    let command = Command {
        thd,
        protocol,
        text: parsed.cpp.text(text).into(),
        param_list: parsed.param_list,
        params: Vec::new(),
        only_prepare: Some(answer),
    };
    type Prepare = Box<dyn FnOnce(Command) -> Result<(), Reported>>;
    let prepare: Result<Prepare, Box<Statement>> = match parsed.statement {
        Statement::Call {
            proc_name,
            opt_expr_list,
        } => Ok(Box::new(move |command| {
            crate::sp::call(command, &proc_name, opt_expr_list)
        })),
        Statement::Explain(explain) if matches!(explain.explainable, Explainable::Statement(_)) => {
            Ok(Box::new(|command| explain_statement(command, *explain)))
        }
        Statement::Show(show) if sql_show::is_query(&show) => Ok(Box::new(|command| sql_show::execute(command, *show))),
        Statement::Set(set) => Ok(Box::new(|command| crate::set_var::execute(command, *set))),
        Statement::CreateTable(create) if has_query(&create) => {
            Ok(Box::new(|command| crate::sql_create_select::prepare(command, *create)))
        }
        other => command_of(other).map(|(sqlcom, make_cmd)| {
            Box::new(move |command: Command| sql_select::execute(command, sqlcom, make_cmd)) as Prepare
        }),
    };
    match prepare {
        Ok(prepare) => {
            let prepared = prepare(command);
            MdlContext::release_statement_locks(thd);
            if thd.server_status & session::SERVER_STATUS_IN_TRANS == 0 {
                MdlContext::release_transactional_locks(thd);
            }
            prepared
        }
        Err(_) => match answer {
            Some(id) => {
                let warnings = thd.da().conditions.len() as u64;
                protocol.store_ps_status(thd, id, 0, count, warnings)?;
                // Only a LIMIT can have one here.
                let mut items = Items::default();
                let mut number = || {
                    let mut param = Item::param(0);
                    param.base.set_data_type_longlong();
                    param.base.unsigned_flag = true;
                    items.add(param)
                };
                let params: Vec<ItemId> = (0..count).map(|_| number()).collect();
                match params.is_empty() {
                    true => Ok(()),
                    false => items.send_result_metadata(thd, protocol, &params, SEND_EOF),
                }
            }
            None => Ok(()),
        },
    }
}

fn has_query(create: &PtCreateTableStmt) -> bool {
    matches!(&create.definition, CreateTableDefinition::Elements(e) if e.opt_query_expression.is_some())
}

/// The end of PREPARE for a statement whose parts are resolved
pub fn end_prepare(r: &mut Resolver, protocol: &mut Protocol, answer: Option<u32>) -> Result<(), Reported> {
    keep_types(r);
    answer.map_or(Ok(()), |id| send_statement(r, protocol, id, false))
}

/// `send_statement`: the statement as COM_STMT_PREPARE tells it, once it is resolved.
pub fn send_statement(r: &mut Resolver, protocol: &mut Protocol, id: u32, has_rows: bool) -> Result<(), Reported> {
    let columns: Vec<ItemId> = match r.lex.unit.filter(|_| has_rows) {
        Some(unit) => r.visible_fields(r.lex.global_parameters(unit)),
        None => Vec::new(),
    };
    let params = r.lex.param_list.clone();
    let warnings = r.thd.da().conditions.len() as u64;
    protocol.store_ps_status(r.thd, id, columns.len() as u16, params.len() as u16, warnings)?;
    if !params.is_empty() {
        r.items.send_result_metadata(r.thd, protocol, &params, SEND_EOF)?;
    }
    if !columns.is_empty() {
        r.items.send_result_metadata(r.thd, protocol, &columns, SEND_EOF)?;
    }
    Ok(())
}

/// Notes the types of the parameters once a statement is resolved.
pub fn keep_types(r: &mut Resolver) {
    if r.lex.param_list.is_empty() {
        return;
    }
    let of = |&id: &ItemId| {
        let (pinned, inherited) = match &r.items[id].kind {
            ItemKind::Param(p) => (p.type_pinned, p.type_inherited),
            _ => (false, false),
        };
        let base = r.items[id].base.clone();
        ParamType {
            base,
            pinned,
            inherited,
            makes_column: false,
        }
    };
    let types = r.lex.param_list.iter().map(of).collect();
    r.thd.slot::<PreparedStatements>().types = types;
}

/// The same for CREATE TABLE ... SELECT, whose columns get the types of the parameters.
pub fn keep_types_of_columns(r: &mut Resolver) {
    keep_types(r);
    let types = &mut r.thd.slot::<PreparedStatements>().types;
    types.iter_mut().for_each(|t| t.makes_column = true);
}

/// `check_parameter_types`: whether the value can be taken with the type that the parameter has.
fn fits(value: &mut ParamValue, to: &ParamType) -> bool {
    use CachedValue::*;
    // A text that is no such value would be stored as 0, and NULL makes a column of text.
    if to.makes_column && !to.pinned && matches!(value.value, Null | String(_)) && !to.base.data_type.is_string() {
        return false;
    }
    if to.pinned || to.inherited || matches!(value.value, Null) {
        return true;
    }
    let to = &to.base;
    let is_int = matches!(value.value, Int(_));
    let is_number = matches!(value.value, Int(_) | Decimal(_) | Real(_));
    if let String(text) = &value.value {
        // What `convert_value` left as text is no number, or one beyond all integers.
        if to.result_type() == ItemResult::Int {
            let mut number = mysys::my_decimal::MyDecimal::default();
            let (error, end) = mysys::decimal::string2decimal(text.as_bytes(), &mut number);
            if error == mysys::decimal::E_DEC_OVERFLOW && end == text.len() {
                value.value = Decimal(number);
                return false;
            }
        }
        return true;
    }
    match to.data_type {
        FieldType::Year => is_int,
        FieldType::Bool
        | FieldType::Tiny
        | FieldType::Short
        | FieldType::Int24
        | FieldType::Long
        | FieldType::Longlong
        | FieldType::Bit => is_int && value.unsigned == to.unsigned_flag,
        FieldType::Newdecimal => matches!(value.value, Int(_) | Decimal(_)),
        FieldType::Float | FieldType::Double => is_number,
        FieldType::Date => is_number || matches!(value.value, Date(_)),
        FieldType::Time => is_number || matches!(value.value, Time(_) | Datetime(_)),
        FieldType::Datetime => true,
        _ => false,
    }
}

/// `insert_parameters`, `set_from_user_var`: what a parameter of a pinned type accepts.
fn check_pinned(thd: &mut Thd, value: &mut ParamValue, to: &ItemBase, is_command: bool) -> Result<(), Reported> {
    use CachedValue::*;
    let function = if is_command { "EXECUTE" } else { "mysqld_stmt_execute" };
    let is_integer = to.result_type() == ItemResult::Int;
    match &value.value {
        Null => return Ok(()),
        Int(_) => {}
        Decimal(_) | Real(_) if !is_integer => {}
        // The protocol brings numbers as text, too.
        String(_) if !is_command => {
            let mut item = Item::param(0);
            item.bind_param(&value.value, value.unsigned);
            item.base = to.clone();
            let mut items = Items::default();
            let id = items.add(item);
            let mut cx = EvalContext {
                thd,
                items: &items,
                tables: &mut OpenTables::default(),
                services: &NoServices,
            };
            value.value = match is_integer {
                true => Int(cx.val_int(id)?.unwrap_or(0)),
                false => Real(cx.val_real(id)?.unwrap_or(0.0)),
            };
            value.unsigned = to.unsigned_flag;
            thd.check_error()?;
            // The statement that begins now forgets what was said of the text.
            thd.da().reset_conditions();
        }
        _ => return Err(thd.my_error(ER_WRONG_ARGUMENTS, &[function.into()])),
    }
    if let Int(v) = value.value
        && is_integer
        && v < 0
        && value.unsigned != to.unsigned_flag
    {
        let name = match (is_command, to.unsigned_flag) {
            (true, true) => "unsigned integer",
            (true, false) => "signed integer",
            (false, _) => "SIGNED INTEGER",
        };
        return Err(thd.my_error(ER_DATA_OUT_OF_RANGE, &[name.into(), function.into()]));
    }
    if is_integer {
        value.unsigned = to.unsigned_flag;
    }
    Ok(())
}

/// `Item_param::set_str` and `convert_value`: a text becomes a number or a date where the parameter is one, or comes into the character set
/// of its place. `to`: the type that the parameter has, if it is known.
fn convert(thd: &mut Thd, value: &mut ParamValue, to: Option<&ItemBase>) -> Result<(), Reported> {
    let to = to.filter(|to| to.data_type != FieldType::Invalid);
    let mut actual = None;
    if let CachedValue::String(text) = &value.value
        && text.charset() != strings::my_charset_bin
    {
        let own = to.filter(|to| to.result_type() == ItemResult::String && !to.is_temporal());
        let own = own
            .map(|to| to.collation.collation)
            .filter(|&cs| cs != strings::my_charset_bin);
        actual = own.or(thd.variables.collation_connection.get());
    }
    if let Some(to) = to {
        let mut item = Item::param(0);
        item.bind_param(&value.value, value.unsigned);
        if let ItemKind::Param(param) = &item.kind {
            if let Some(actual) = actual {
                param.collation_actual.set(actual);
            }
            param.convert_value(thd, to)?;
            value.unsigned = param.unsigned_actual.get();
            if let Some(converted) = param.value.take() {
                value.value = converted;
            }
        }
    }
    if let (CachedValue::String(text), Some(actual)) = (&value.value, actual)
        && text.charset() != actual
    {
        let mut converted = SqlString::default();
        converted.copy_converted(text.as_bytes(), text.charset(), actual);
        value.value = CachedValue::String(SqlString::from_vec(converted.into_vec(), actual));
    }
    Ok(())
}

/// What the parser warns of was said by PREPARE.
struct SilenceParser;

impl InternalErrorHandler for SilenceParser {
    fn handle_condition(&mut self, condition: &mut SqlCondition) -> bool {
        condition.severity != Severity::Error
    }
    fn as_any(self: Box<Self>) -> Box<dyn std::any::Any> {
        self
    }
}

/// `execute_loop`
fn execute(
    thd: &mut Thd,
    protocol: &mut Protocol,
    place: usize,
    mut params: Vec<ParamValue>,
    open_cursor: bool,
) -> Result<(), Reported> {
    count_com(thd, const { com_index("stmt_execute") });
    let statement = &mut thd.slot::<PreparedStatements>().statements[place];
    if statement.in_use {
        return Err(thd.my_error(ER_PS_NO_RECURSION, &[]));
    }
    statement.in_use = true;
    close_cursor(thd, place);
    let statement = &mut thd.slot::<PreparedStatements>().statements[place];
    let types = statement.types.clone();
    statement.long_data.iter_mut().for_each(Vec::clear);
    statement.params.iter_mut().for_each(|p| p.long_data = false);
    let (psi, digest, shown) = (
        statement.psi.0.clone(),
        statement.digest.clone(),
        statement.shown.clone(),
    );
    let is_command = statement.name.is_none();
    let (id, text, options, db) = (
        statement.id,
        statement.text.clone(),
        statement.options,
        statement.db.clone(),
    );
    let converted = params.iter_mut().enumerate().try_for_each(|(i, param)| {
        let to = types.get(i);
        if let Some(to) = to.filter(|to| to.pinned) {
            check_pinned(thd, param, &to.base, !is_command)?;
        }
        convert(thd, param, to.map(|to| &to.base))
    });
    if let Err(reported) = converted {
        if let Some(statement) = thd.slot::<PreparedStatements>().by_id(id) {
            statement.in_use = false;
        }
        return Err(reported);
    }
    // With one value that does not fit all are taken as they come, which is the statement prepared again.
    let mut all_fit = types.len() == params.len();
    for (param, to) in params.iter_mut().zip(&types) {
        all_fit &= fits(param, to);
    }
    if all_fit {
        for (param, to) in params.iter_mut().zip(&types) {
            param.derived = Some(Box::new(to.base.clone()));
        }
    }
    if is_command {
        thd.set_query_for_display(&shown);
        thd.rewritten_query = (!Arc::ptr_eq(&shown, &text)).then(|| shown.clone());
    }
    if let Some(locker) = thd.statement_psi_locker() {
        if let Some(psi) = psi {
            locker.set_prepared(psi, true);
        }
        if let Some(digest) = digest.clone().filter(|_| is_command) {
            locker.set_digest(digest);
        }
    }
    if !is_command {
        show_inner_statement(thd, &shown, digest.as_ref());
    }
    thd.slot::<PreparedStatements>().types.clear();
    // `mysql_opt_change_db`
    let saved_db = thd.db().cloned();
    thd.set_db(db);
    thd.push_internal_handler(Box::new(SilenceParser));
    let parsed = parse_sql(thd, &text, &options);
    thd.pop_internal_handler();
    let done = match parsed.and_then(|(parsed, _)| {
        if open_cursor && !is_dml(&parsed.statement) {
            return Err(thd.my_error(ER_WRONG_ARGUMENTS, &["with cursor".into()]));
        }
        thd.slot::<CursorWish>().wanted =
            open_cursor && matches!(parsed.statement, Statement::Select(_) | Statement::Show(_));
        let whole = with_params(thd, &text, &parsed.param_list, &params)?;
        // A text with a password is logged as it was rewritten.
        let logged = if Arc::ptr_eq(&shown, &text) { &whole } else { &shown };
        log_inner_statement(thd, EnumServerCommand::StmtExecute, logged);
        thd.set_query(Some(whole));
        *thd.slot() = StatementStart(None);
        Ok(parsed)
    }) {
        Ok(parsed) => {
            let again = std::mem::replace(&mut thd.is_resolved_again, true);
            let done = mysql_execute_command(thd, protocol, &text, parsed, true, params);
            thd.is_resolved_again = again;
            done
        }
        Err(reported) => Err(reported),
    };
    thd.set_db(saved_db);
    let CursorWish { made, .. } = std::mem::take(thd.slot());
    let (done, mut cursor) = match (done, made) {
        (Ok(()), Some(table)) => match sql_cursor::open(thd, table) {
            Ok(table) => (Ok(()), Some(table)),
            Err(reported) => (Err(reported), None),
        },
        (done, mut made) => {
            sql_cursor::close(thd, &mut made);
            (done, None)
        }
    };
    let all = thd.slot::<PreparedStatements>();
    let types = std::mem::take(&mut all.types);
    if let Some(statement) = all.by_id(id) {
        statement.in_use = false;
        statement.cursor = cursor.take();
        // Those that were used stay, with what resolving said of them the first time.
        if !types.is_empty() && !all_fit {
            statement.types = types;
        }
    }
    done
}

/// `SQL_CMD_DML`: the statements that a cursor may be asked for. Only those that are queries get one.
fn is_dml(statement: &Statement) -> bool {
    matches!(
        statement,
        Statement::Select(_)
            | Statement::Do(_)
            | Statement::Insert(_)
            | Statement::Update(_)
            | Statement::Delete(_)
            | Statement::Call { .. }
            | Statement::Show(_)
            | Statement::Explain(_)
    )
}

/// `mysql_sql_stmt_prepare`
pub fn sql_prepare(command: Command, name: &[u8], code: PrepareSrc) -> Result<(), Reported> {
    let Command { thd, protocol, .. } = command;
    let place = thd.slot::<PreparedStatements>().position(name);
    if let Some(place) = place {
        let all = thd.slot::<PreparedStatements>();
        if all.statements[place].in_use {
            return Err(thd.my_error(ER_PS_NO_RECURSION, &[]));
        }
        remove(thd, place);
    }
    // `get_dynamic_sql_string`
    let text: Vec<u8> = match code {
        PrepareSrc::Text(text) => text.to_vec(),
        PrepareSrc::Variable(name) => {
            let client = client_charset(thd);
            let value = thd.slot::<UserVars>().get(&name).map(|v| v.value.clone());
            text_of(value.unwrap_or(CachedValue::Null), client)
        }
    };
    prepare(thd, protocol, Some(name.into()), text.into(), false)?;
    thd.my_ok(0, 0, b"Statement prepared");
    Ok(())
}

fn client_charset(thd: &Thd) -> &'static CharsetInfo {
    thd.variables.character_set_client.get().expect("it cannot be NULL")
}

/// A variable as the text of a statement: NULL becomes the word, which is a syntax error where it stands.
fn text_of(value: CachedValue, client: &'static CharsetInfo) -> Vec<u8> {
    let mut text = SqlString::default();
    match value {
        CachedValue::String(s) => {
            text.copy_converted(s.as_bytes(), s.charset(), client);
        }
        CachedValue::Null => return b"NULL".to_vec(),
        CachedValue::Int(v) => return v.to_string().into_bytes(),
        CachedValue::Real(v) => return v.to_string().into_bytes(),
        CachedValue::Decimal(v) => {
            let mut buf = [0; 82];
            let (_, length) = mysys::decimal::decimal2string(&v, &mut buf, 0, 0);
            return buf[..length].to_vec();
        }
        _ => unreachable!("a variable has none of the other types"),
    }
    text.into_vec()
}

/// `mysql_sql_stmt_execute`: `names` are the variables after USING.
pub fn sql_execute(command: Command, name: &[u8], names: &[parser::LexString]) -> Result<(), Reported> {
    let Command { thd, protocol, .. } = command;
    let unknown = |thd: &mut Thd| Err(thd.my_error(ER_UNKNOWN_STMT_HANDLER, &[name.into(), "EXECUTE".into()]));
    let Some(place) = thd.slot::<PreparedStatements>().position(name) else {
        return unknown(thd);
    };
    if thd.slot::<PreparedStatements>().statements[place].params.len() != names.len() {
        return Err(thd.my_error(ER_WRONG_ARGUMENTS, &["EXECUTE".into()]));
    }
    let mut params = Vec::with_capacity(names.len());
    for name in names {
        let var = thd.slot::<UserVars>().get(name);
        params.push(var.map_or(ParamValue::null(), |var| ParamValue {
            value: var.value.clone(),
            unsigned: var.unsigned_flag,
            derived: None,
        }));
    }
    execute(thd, protocol, place, params, false)?;
    match thd.slot::<PreparedStatements>().out_params.take() {
        Some(params) => params.store(thd, names),
        None => Ok(()),
    }
}

/// `mysql_sql_stmt_close`
pub fn sql_deallocate(command: Command, name: &[u8]) -> Result<(), Reported> {
    let thd = command.thd;
    let all = thd.slot::<PreparedStatements>();
    let Some(place) = all.position(name) else {
        let args = [name.into(), "DEALLOCATE PREPARE".into()];
        return Err(thd.my_error(ER_UNKNOWN_STMT_HANDLER, &args));
    };
    if all.statements[place].in_use {
        return Err(thd.my_error(ER_PS_NO_RECURSION, &[]));
    }
    let (text, digest) = (
        all.statements[place].shown.clone(),
        all.statements[place].digest.clone(),
    );
    remove(thd, place);
    count_com(thd, const { com_index("stmt_close") });
    show_inner_statement(thd, &text, digest.as_ref());
    thd.my_ok(0, 0, b"");
    Ok(())
}

/// COM_STMT_PREPARE
pub fn stmt_prepare(thd: &mut Thd, protocol: &mut Protocol, query: &[u8]) {
    thd.reset_for_next_command();
    thd.da().reset_status();
    thd.da().reset_conditions();
    if prepare(thd, protocol, None, query.into(), true).is_ok() && protocol.flush(thd).is_ok() {
        thd.da().disable_status();
    }
}

/// What COM_STMT_EXECUTE needs to know before it is read.
pub fn stmt_params(thd: &mut Thd, id: u32) -> Option<Vec<StmtParam>> {
    let statement = thd.slot::<PreparedStatements>().by_id(id)?;
    Some(statement.params.clone())
}

fn unknown_handler(thd: &mut Thd, id: u32) {
    let id = id.to_string();
    thd.my_error(ER_UNKNOWN_STMT_HANDLER, &[(&id).into(), "mysql_stmt_precheck".into()]);
}

/// COM_STMT_EXECUTE
pub fn stmt_execute(thd: &mut Thd, protocol: &mut Protocol, how: StmtExecute<'_>) {
    thd.reset_for_next_command();
    thd.da().reset_status();
    thd.da().reset_conditions();
    let all = thd.slot::<PreparedStatements>();
    let Some(place) = all.statements.iter().position(|s| s.id == how.stmt_id) else {
        unknown_handler(thd, how.stmt_id);
        return;
    };
    let statement = &mut all.statements[place];
    let count = statement.params.len();
    if how.parameters.len() < count {
        thd.my_error(ER_WRONG_ARGUMENTS, &["COM_STMT_EXECUTE".into()]);
        return;
    }
    let long: Vec<Option<Vec<u8>>> = (statement.params.iter().zip(&statement.long_data))
        .map(|(p, data)| p.long_data.then(|| data.clone()))
        .collect();
    for (param, sent) in statement.params.iter_mut().zip(how.parameters) {
        param.field_type = sent.field_type;
    }
    let text = statement.text.clone();
    thd.set_query(Some(text));
    let mut params = Vec::with_capacity(count);
    for (sent, long) in how.parameters.iter().zip(long) {
        match set_parameter(thd, sent, long) {
            Ok(value) => params.push(value),
            Err(_) => return,
        }
    }
    // Its error is in the diagnostics area.
    let open_cursor = how.open_cursor & CURSOR_TYPE_READ_ONLY != 0;
    if execute(thd, protocol, place, params, open_cursor).is_ok()
        && let Some(params) = thd.slot::<PreparedStatements>().out_params.take()
    {
        let _ = params.send(thd, protocol);
    }
}

/// COM_STMT_FETCH
pub fn stmt_fetch(thd: &mut Thd, protocol: &mut Protocol, id: u32, num_rows: u32) {
    thd.da().reset_status();
    thd.da().reset_conditions();
    let Some(statement) = thd.slot::<PreparedStatements>().by_id(id) else {
        return unknown_handler(thd, id);
    };
    let cursor = statement.cursor.take();
    count_com(thd, const { com_index("stmt_fetch") });
    let cursor = sql_cursor::fetch(thd, protocol, cursor, id, num_rows);
    if let Some(statement) = thd.slot::<PreparedStatements>().by_id(id) {
        statement.cursor = cursor;
    }
}

/// COM_STMT_SEND_LONG_DATA
pub fn stmt_send_long_data(thd: &mut Thd, id: u32, param_number: u16, data: &[u8]) {
    let Some(statement) = thd.slot::<PreparedStatements>().by_id(id) else {
        return;
    };
    let place = param_number as usize;
    if let Some(param) = statement.params.get_mut(place) {
        param.long_data = true;
        statement.long_data[place].extend_from_slice(data);
        count_com(thd, const { com_index("stmt_send_long_data") });
    }
    general_log_write(thd, EnumServerCommand::StmtSendLongData, b"");
}

/// COM_STMT_CLOSE
pub fn stmt_close(thd: &mut Thd, id: u32) {
    let all = thd.slot::<PreparedStatements>();
    if let Some(place) = all.statements.iter().position(|s| s.id == id) {
        remove(thd, place);
        count_com(thd, const { com_index("stmt_close") });
        general_log_write(thd, EnumServerCommand::StmtClose, b"");
    }
}

/// COM_STMT_RESET
pub fn stmt_reset(thd: &mut Thd, id: u32) {
    let all = thd.slot::<PreparedStatements>();
    let Some(place) = all.statements.iter().position(|s| s.id == id) else {
        return unknown_handler(thd, id);
    };
    close_cursor(thd, place);
    count_com(thd, const { com_index("stmt_reset") });
    let statement = &mut thd.slot::<PreparedStatements>().statements[place];
    statement.long_data.iter_mut().for_each(Vec::clear);
    statement.params.iter_mut().for_each(|p| p.long_data = false);
    general_log_write(thd, EnumServerCommand::StmtReset, b"");
    thd.my_ok(0, 0, b"");
}

/// `Prepared_statement::insert_parameters`: a value of the binary protocol.
fn set_parameter(thd: &mut Thd, sent: &PsParam, long: Option<Vec<u8>>) -> Result<ParamValue, Reported> {
    let bytes = match (&long, sent.value) {
        (Some(long), _) => &long[..],
        (None, Some(value)) => value,
        (None, None) => return Ok(ParamValue::null()),
    };
    let wide = |bytes: &[u8]| {
        let mut all = [0; 8];
        let n = bytes.len().min(8);
        all[..n].copy_from_slice(&bytes[..n]);
        u64::from_le_bytes(all)
    };
    let unsigned = sent.unsigned_type;
    let value = match sent.field_type {
        FieldType::Tiny | FieldType::Bool if !unsigned => CachedValue::Int(i64::from(wide(bytes) as i8)),
        FieldType::Short | FieldType::Year if !unsigned => CachedValue::Int(i64::from(wide(bytes) as i16)),
        FieldType::Long | FieldType::Int24 if !unsigned => CachedValue::Int(i64::from(wide(bytes) as i32)),
        FieldType::Tiny
        | FieldType::Bool
        | FieldType::Short
        | FieldType::Year
        | FieldType::Long
        | FieldType::Int24
        | FieldType::Longlong => CachedValue::Int(wide(bytes) as i64),
        FieldType::Float => CachedValue::Real(f64::from(f32::from_bits(wide(bytes) as u32))),
        FieldType::Double => CachedValue::Real(f64::from_bits(wide(bytes))),
        FieldType::Decimal | FieldType::Newdecimal => {
            let mut value = mysys::my_decimal::MyDecimal::default();
            mysys::decimal::string2decimal(bytes, &mut value);
            CachedValue::Decimal(value)
        }
        FieldType::Null => CachedValue::Null,
        FieldType::Time => match binary_time(bytes) {
            Some(time) => CachedValue::Time((&time).into()),
            None => return Err(out_of_range(thd, "TIME")),
        },
        FieldType::Date => match binary_datetime(bytes, TimestampType::Date) {
            Some(date) => CachedValue::Date((&date).into()),
            None => return Err(out_of_range(thd, "DATE")),
        },
        FieldType::Datetime | FieldType::Timestamp => match binary_datetime(bytes, TimestampType::Datetime) {
            Some(dt) => CachedValue::Datetime(dt),
            None => return Err(out_of_range(thd, "DATETIME")),
        },
        _ => {
            let source = match sent.field_type.is_blob() {
                true => strings::my_charset_bin,
                false => client_charset(thd),
            };
            CachedValue::String(SqlString::from_bytes(bytes, source))
        }
    };
    Ok(ParamValue {
        value,
        unsigned,
        derived: None,
    })
}

fn out_of_range(thd: &mut Thd, name: &'static str) -> Reported {
    thd.my_error(ER_DATA_OUT_OF_RANGE, &[name.into(), "set_parameter_value".into()])
}

fn number(bytes: &[u8], at: usize, length: usize) -> u32 {
    let part = bytes.get(at..at + length).unwrap_or_default();
    part.iter().rev().fold(0, |n, &b| n << 8 | u32::from(b))
}

/// A DATE, or a DATETIME of 0, 4, 7, 11 or, with an offset, 13 bytes; `None` if a part is out of range.
fn binary_datetime(bytes: &[u8], time_type: TimestampType) -> Option<MysqlTime> {
    let is_date = time_type == TimestampType::Date;
    let time = |at, length| if is_date { 0 } else { number(bytes, at, length) };
    let mut value = MysqlTime {
        year: number(bytes, 0, 2),
        month: number(bytes, 2, 1),
        day: number(bytes, 3, 1),
        hour: time(4, 1),
        minute: time(5, 1),
        second: time(6, 1),
        second_part: time(7, 4),
        time_type,
        ..MysqlTime::ZERO_DATETIME
    };
    if !is_date && bytes.len() >= 13 {
        value.time_zone_displacement = i32::from(number(bytes, 11, 2) as i16) * 60;
        value.time_type = TimestampType::DatetimeTz;
    }
    (!check_datetime_range(&value)).then_some(value)
}

/// A TIME of 0, 8 or 12 bytes, with the check of `Time_val::make_time`.
fn binary_time(bytes: &[u8]) -> Option<MysqlTime> {
    let hour = u64::from(number(bytes, 1, 4)) * 24 + u64::from(number(bytes, 5, 1));
    let value = MysqlTime {
        neg: number(bytes, 0, 1) != 0,
        hour: hour as u32,
        minute: number(bytes, 6, 1),
        second: number(bytes, 7, 1),
        second_part: number(bytes, 8, 4),
        time_type: TimestampType::Time,
        ..MysqlTime::ZERO_DATETIME
    };
    let fits = hour <= 838 && (hour != 838 || value.second_part == 0);
    (fits && !check_datetime_range(&value)).then_some(value)
}
