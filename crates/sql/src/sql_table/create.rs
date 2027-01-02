// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/sql_table.cc (mysql_create_table, create_table_impl, rea_create_base_table,
// prepare_check_constraints_for_create), sql/sql_cmd_ddl_table.cc (Sql_cmd_create_table::execute), sql/sql_gipk.cc,
// sql/sql_check_constraint.cc.

//! CREATE TABLE.

use super::foreign_key::adjust_fk_children_after_parent_def_change;
use super::prepare::Prepare;
use super::{FN_REFLEN, build_table_filename, build_tmptable_filename};
use crate::dd_sql_view::{Change, update_referencing_views_metadata};
use crate::error_handler::KeyLengthErrorHandler;
use crate::handler::*;
use crate::lock::{lock_constraint_names, lock_fk_tables_and_parents, lock_new_table_name, lock_tablespaces_of};
use crate::mdl::{MdlType, Namespace};
use crate::partition_info::{check_partition_info, fix_parser_data, partition_info_of};
use crate::sql_alter::*;
use crate::sql_base::{TemporaryTable, TemporaryTables, find_temporary_table};
use crate::sql_create_select::CreateSelect;
use crate::sql_parse::Params;
use crate::sql_partition::store_partitioning;
use crate::statement_log;
use crate::system_tables::is_dd_table;
use crate::table::{TableName, same_ident, table_name};
use crate::table_generators::{open_generators, set_base_columns};
use crate::transaction;
use crate::value_generator::{Source, StatementItems};
use dd::dd_table::{self, CreateTable, ForeignKeySpec, GENERATED_INVISIBLE_PK_NAME};
use dd::utils::my_time_t_to_ull_datetime;
use dd::{AbstractTable, DictionaryClient, EnumEncryptionType, Kind, Schema, Table};
use errors::*;
use handler::*;
use parser::{
    CreateTableDefinition, KeyType, PtCreateTableOption, PtCreateTableStmt, PtTableElement, Statement, TableType,
};
use session::charset::CollationId;
use session::sql_mode::{MODE_NO_DIR_IN_CREATE, MODE_NO_ENGINE_SUBSTITUTION};
use session::stages::stage_creating_table;
use session::{GLOBAL, Reported, Severity, Thd};
use std::sync::Arc;
use strings::my_charset_utf8mb4_0900_ai_ci;

/// `contextualize` of the elements and options
fn contextualize(
    thd: &mut Thd,
    text: &[u8],
    name: &TableName,
    elements: Option<Vec<PtTableElement>>,
    options: Vec<PtCreateTableOption>,
) -> Result<(StatementItems, AlterInfo, CreateInfo), Reported> {
    let (mut items, mut alter_info) = (StatementItems::new(text), AlterInfo::default());
    let mut create_info = CreateInfo::default();
    for element in elements.unwrap_or_default() {
        alter_info.add_element(thd, &mut items, name, element)?;
    }
    for option in options {
        create_info.add_option(thd, &mut alter_info, option)?;
    }
    Ok((items, alter_info, create_info))
}

/// What PREPARE refuses already, which MySQL sees while it parses CREATE TABLE
pub fn check_create_table(thd: &mut Thd, text: &[u8], stmt: PtCreateTableStmt) -> Result<(), Reported> {
    let CreateTableDefinition::Elements(elements) = stmt.definition else {
        return Ok(());
    };
    let name = table_name(thd, &stmt.table_name)?;
    let (list, options) = (elements.opt_table_element_list, elements.opt_create_table_options);
    contextualize(thd, text, &name, list, options).map(|_| ())
}

/// CREATE TABLE. `text` is the statement, in which the positions of its tree count.
pub fn create_table(thd: &mut Thd, text: &[u8], stmt: PtCreateTableStmt, params: Params) -> Result<(), Reported> {
    let name = table_name(thd, &stmt.table_name)?;
    let elements = match stmt.definition {
        CreateTableDefinition::Elements(elements) => *elements,
        CreateTableDefinition::Like(source) => {
            let is_temporary = stmt.table_type == TableType::Temporary;
            return super::like::create_like_table(thd, &name, &source, is_temporary, stmt.only_if_not_exists);
        }
    };
    let not_yet = [(stmt.table_type == TableType::External, "external tables")];
    if let Some((_, what)) = not_yet.iter().find(|n| n.0) {
        return Err(thd.my_error(ER_NOT_SUPPORTED_YET, &[(*what).into()]));
    }
    let (list, options) = (elements.opt_table_element_list, elements.opt_create_table_options);
    let (mut items, mut alter_info, mut create_info) = contextualize(thd, text, &name, list, options)?;
    if stmt.table_type == TableType::Temporary {
        create_info.info.options |= HA_LEX_CREATE_TMP_TABLE;
    }
    if stmt.only_if_not_exists {
        create_info.info.options |= HA_LEX_CREATE_IF_NOT_EXISTS;
    }
    alter_info.flags &= !ALTER_OPTIONS;
    choose_engine(thd, &mut create_info, &name)?;
    let hton = create_info.hton().clone();
    validate_tablespace_name(thd, create_info.info.tablespace.as_deref(), &hton)?;
    if let Some(tree) = elements.opt_partitioning {
        let (mut info, _) = partition_info_of(thd, text, *tree)?;
        fix_parser_data(thd, &mut info)?;
        validate_partition_tablespace_names(thd, &info, &hton)?;
        create_info.part_info = Some(Box::new(info));
    }
    let refused = match () {
        () if !create_info.transactional_ddl => None,
        () if elements.opt_query_expression.is_some() => Some("with CREATE TABLE ... AS SELECT statement."),
        () if create_info.hton().flags() & HTON_SUPPORTS_ATOMIC_DDL == 0 => {
            Some("with engine that does not support atomic DDL.")
        }
        () if create_info.is_temporary() => Some("to create temporary tables."),
        () => None,
    };
    if let Some(what) = refused {
        return Err(thd.my_error(ER_NOT_ALLOWED_WITH_START_TRANSACTION, &[what.into()]));
    }
    if let Some(query) = elements.opt_query_expression {
        let create = CreateSelect {
            name: &name,
            create_info: &mut create_info,
            alter_info: &mut alter_info,
            items: &mut items,
            if_not_exists: stmt.only_if_not_exists,
            on_duplicate: elements.on_duplicate,
        };
        return create.execute(thd, text, params, query);
    }
    let created = mysql_create_table(
        thd,
        &name,
        &mut create_info,
        &mut alter_info,
        &mut items,
        stmt.only_if_not_exists,
    );
    let created = created.and_then(|()| match create_info.is_temporary() {
        true => Ok(()),
        false => update_referencing_views_metadata(thd, &name, None, Change::Update),
    });
    if create_info.transactional_ddl {
        match &created {
            Ok(()) => {
                transaction::begin_transactional_ddl(thd, name);
                thd.my_ok(0, 0, b"");
            }
            Err(_) => drop(transaction::trans_rollback(thd)),
        }
        return created;
    }
    end_statement(thd, created)
}

/// The object that a CREATE TABLE statement describes, without a lock or a trace of it in the dictionary: for the tables of the server that
/// `hton` computes.
pub(crate) fn definition_of(
    thd: &mut Thd,
    text: &str,
    hton: &Arc<dyn Handlerton>,
) -> Result<(String, Table), Reported> {
    let options = query::parser_options(thd)?;
    let (parsed, _) = query::parse_sql(thd, text.as_bytes(), &options)?;
    let Statement::CreateTable(stmt) = parsed.statement else {
        unreachable!("the server's own definitions are of tables")
    };
    let name = table_name(thd, &stmt.table_name)?;
    let CreateTableDefinition::Elements(elements) = stmt.definition else {
        unreachable!("the server's own definitions have columns")
    };
    let mut items = StatementItems::new(text.as_bytes());
    let (mut alter_info, mut create_info) = (AlterInfo::default(), CreateInfo::default());
    for element in elements.opt_table_element_list.unwrap_or_default() {
        alter_info.add_element(thd, &mut items, &name, element)?;
    }
    for option in elements.opt_create_table_options {
        create_info.add_option(thd, &mut alter_info, option)?;
    }
    create_info.info.db_type = Some(hton.clone());
    let schema = Schema {
        name: name.db.clone(),
        default_collation_id: strings::my_charset_utf8mb4_0900_ai_ci.number.into(),
        ..Schema::default()
    };
    set_table_default_charset(thd, &mut create_info, &schema)?;
    let file = hton.create_handler(false);
    let mut prepare = Prepare {
        db: &name.db,
        table_name: &name.table_name,
        create_info: &mut create_info,
        alter_info: &mut alter_info,
        items: &mut items,
        file: &*file,
        select_field_count: 0,
        is_alter: false,
    };
    let keys = prepare.prepare(thd)?;
    prepare.finish(thd)?;
    let def = table_definition(
        thd,
        &schema,
        &name,
        &create_info,
        &alter_info,
        &mut items,
        &keys,
        &[],
        &*file,
        Vec::new(),
    )?;
    Ok((name.db, def))
}

/// What ends every statement of DDL: the commit and the answer, or the way back.
pub(crate) fn end_statement(thd: &mut Thd, done: Result<(), Reported>) -> Result<(), Reported> {
    match done.and_then(|()| transaction::commit_dictionary(thd)) {
        Ok(()) => {
            thd.my_ok(0, 0, b"");
            Ok(())
        }
        Err(reported) => {
            DictionaryClient::rollback_modified_objects(thd);
            Err(reported)
        }
    }
}

/// `HA_CREATE_INFO::set_db_type` and `get_viable_handlerton_for_create`: the engine that is asked for, or another one that may
/// take its place.
fn choose_engine(thd: &mut Thd, create_info: &mut CreateInfo, table: &TableName) -> Result<(), Reported> {
    let is_temporary = create_info.is_temporary();
    let default = if is_temporary {
        ha_default_temp_handlerton(thd)
    } else {
        ha_default_handlerton(thd)
    };
    let is_named = create_info.uses(HA_CREATE_USED_ENGINE);
    let requested = match create_info.info.db_type.clone().or_else(|| default.clone()) {
        Some(hton) => hton,
        None => {
            let variables = &thd.variables;
            let name = if is_temporary {
                variables.default_tmp_storage_engine.as_deref()
            } else {
                variables.default_storage_engine.as_deref()
            };
            let name = String::from_utf8_lossy(name.unwrap_or_default()).into_owned();
            return Err(thd.my_error(ER_UNKNOWN_STORAGE_ENGINE, &[(&name).into()]));
        }
    };
    if is_named && create_info.info.db_type.is_none() {
        let args = [requested.name().into(), (&table.table_name).into()];
        thd.push_warning(Severity::Warning, ER_WARN_USING_OTHER_HANDLER, &args);
    }
    let substitution = is_named && thd.variables.sql_mode & MODE_NO_ENGINE_SUBSTITUTION == 0;
    let alternate = default.filter(|_| substitution);
    let db_type = viable_engine(thd, &table.table_name, is_temporary, requested, alternate)?;
    create_info.info.db_type = Some(db_type);
    Ok(())
}

/// `get_viable_handlerton_for_create_impl`
pub(super) fn viable_engine(
    thd: &mut Thd,
    table_name: &str,
    is_temporary: bool,
    requested: Arc<dyn Handlerton>,
    alternate: Option<Arc<dyn Handlerton>>,
) -> Result<Arc<dyn Handlerton>, Reported> {
    let is_viable = |hton: &Arc<dyn Handlerton>| {
        !ha_is_storage_engine_disabled(&**hton) && !(is_temporary && hton.flags() & HTON_TEMPORARY_NOT_SUPPORTED != 0)
    };
    let name = requested.name();
    Ok(match alternate {
        _ if is_viable(&requested) => requested,
        Some(other) if is_viable(&other) => {
            if ha_is_storage_engine_disabled(&*requested) {
                thd.push_warning(Severity::Warning, ER_DISABLED_STORAGE_ENGINE, &[name.into()]);
                let args = [other.name().into(), table_name.into()];
                thd.push_warning(Severity::Warning, ER_WARN_USING_OTHER_HANDLER, &args);
            }
            other
        }
        _ if ha_is_storage_engine_disabled(&*requested) => {
            return Err(thd.my_error(ER_DISABLED_STORAGE_ENGINE, &[name.into()]));
        }
        _ => return Err(thd.my_error(ER_ILLEGAL_HA_CREATE_OPTION, &[name.into(), "TEMPORARY".into()])),
    })
}

/// `prepare_check_constraints_for_create`: names, and what a check may not be.
pub(super) fn prepare_check_constraints(
    thd: &mut Thd,
    table: &TableName,
    alter_info: &mut AlterInfo,
    items: &StatementItems,
    mut number: u32,
) -> Result<(), Reported> {
    for check in &mut alter_info.check_constraint_spec_list {
        if check.name.is_empty() {
            number += 1;
            check.name = format!("{}_chk_{number}", table.table_name);
        }
        let name = check.name.as_str();
        check_ident_length(thd, name)?;
        let columns = items.columns(check.check_expr);
        if let Some(column) = &check.column_name
            && !columns.iter().all(|c| same_ident(c, column))
        {
            return Err(thd.my_error(ER_COLUMN_CHECK_CONSTRAINT_REFERENCES_OTHER_COLUMN, &[name.into()]));
        }
        if !items.is_bool_func(check.check_expr) {
            return Err(thd.my_error(ER_NON_BOOLEAN_EXPR_FOR_CHECK_CONSTRAINT, &[name.into()]));
        }
        items.pre_validate(thd, check.check_expr, name, Source::CheckConstraint)?;
    }
    for check in &alter_info.check_constraint_spec_list {
        for column in items.columns(check.check_expr) {
            let mut fields = alter_info.create_list.iter();
            let Some(field) = fields.find(|f| same_ident(&f.field_name, &column)) else {
                let args = [(&check.name).into(), (&column).into()];
                return Err(thd.my_error(ER_CHECK_CONSTRAINT_REFERS_UNKNOWN_COLUMN, &args));
            };
            if field.masking_policy.is_some() {
                let args = [(&column).into(), "be referenced by a CHECK constraint".into()];
                return Err(thd.my_error(ER_MASKING_POLICY_INCOMPATIBLE_COLUMN_FEATURE, &args));
            }
        }
    }
    Ok(())
}

/// The names of checks and foreign keys are used once in the schema.
pub(super) fn check_constraint_names(
    thd: &mut Thd,
    schema: &Schema,
    alter_info: &AlterInfo,
    fks: &[ForeignKeySpec],
    own_id: u64,
) -> Result<(), Reported> {
    let checks = alter_info.check_constraint_spec_list.iter().map(|c| &c.name);
    lock_constraint_names(thd, Namespace::CheckConstraint, &schema.name, checks)?;
    lock_constraint_names(thd, Namespace::ForeignKey, &schema.name, fks.iter().map(|fk| &fk.name))?;
    for check in &alter_info.check_constraint_spec_list {
        let has = |t: &Table| t.id != own_id && t.check_constraints.iter().any(|c| same_ident(&c.name, &check.name));
        let twice = alter_info
            .check_constraint_spec_list
            .iter()
            .filter(|c| same_ident(&c.name, &check.name));
        if twice.count() > 1 || DictionaryClient::constraint_exists(thd, schema.id, has)? {
            return Err(thd.my_error(ER_CHECK_CONSTRAINT_DUP_NAME, &[(&check.name).into()]));
        }
    }
    for fk in fks {
        let has = |t: &Table| t.id != own_id && t.foreign_keys.iter().any(|f| same_ident(&f.name, &fk.name));
        if DictionaryClient::constraint_exists(thd, schema.id, has)? {
            return Err(thd.my_error(ER_FK_DUP_NAME, &[(&fk.name).into()]));
        }
    }
    Ok(())
}

/// `is_candidate_table_for_invisible_primary_key_generation`, `validate_and_generate_invisible_primary_key`. Tells whether the table gets one.
fn generate_invisible_primary_key(
    thd: &mut Thd,
    create_info: &CreateInfo,
    alter_info: &mut AlterInfo,
) -> Result<bool, Reported> {
    if !thd.variables.sql_generate_invisible_primary_key
        || thd.is_bootstrap_system_thread()
        || create_info.hton().flags() & HTON_SUPPORTS_GENERATED_INVISIBLE_PK == 0
    {
        return Ok(false);
    }
    let columns = &alter_info.create_list;
    let serves = |key: &KeySpec| {
        let whole = |c: &KeyPartSpec| {
            let mut fields = columns.iter().filter(|f| !f.is_virtual_gcol());
            let field = fields.find(|f| same_ident(&f.field_name, &c.field_name));
            c.expression.is_none() && c.prefix_length == 0 && field.is_some_and(|f| f.flags & NOT_NULL_FLAG != 0)
        };
        !key.is_foreign()
            && (key.key_type == KeyType::Primary || key.key_type == KeyType::Unique && key.columns.iter().all(whole))
    };
    if alter_info.key_list.iter().any(serves) {
        return Ok(false);
    }
    for field in columns {
        if same_ident(&field.field_name, GENERATED_INVISIBLE_PK_NAME) {
            return Err(thd.my_error(ER_GIPK_COLUMN_EXISTS, &[]));
        }
        if field.auto_flags & NEXT_NUMBER != 0 {
            return Err(thd.my_error(ER_GIPK_FAILED_AUTOINC_COLUMN_EXISTS, &[]));
        }
    }
    let field = CreateField::init(
        thd,
        GENERATED_INVISIBLE_PK_NAME,
        FieldType::Longlong,
        None,
        None,
        UNSIGNED_FLAG | NOT_NULL_FLAG | AUTO_INCREMENT_FLAG,
        None,
        false,
        false,
        b"",
        None,
        Vec::new(),
        None,
        false,
        GeometryType::Geometry,
        None,
        None,
        None,
        None,
        HiddenType::HiddenUser,
        false,
    )?;
    alter_info.create_list.insert(0, field);
    let columns = vec![KeyPartSpec::column(GENERATED_INVISIBLE_PK_NAME, 0)];
    alter_info.key_list.push(KeySpec::new(KeyType::Primary, None, columns));
    Ok(true)
}

/// `promote_first_timestamp_column`: without `explicit_defaults_for_timestamp`.
pub(crate) fn promote_first_timestamp_column(columns: &mut [CreateField]) {
    if let Some(field) = columns.iter_mut().find(|f| f.sql_type.is_timestamp())
        && field.flags & NOT_NULL_FLAG != 0
        && field.constant_default.is_none()
        && field.gcol_info.is_none()
        && field.auto_flags == 0
    {
        field.auto_flags = DEFAULT_NOW | ON_UPDATE_NOW;
    }
}

/// `warn_on_deprecated_float_precision`, `_float_unsigned` and `_zerofill`: the parser warns of the types that are written out. The flags
/// say whether the column is unsigned and whether it is filled with zeros.
pub(crate) fn warn_on_deprecated_type(
    thd: &mut Thd,
    sql_type: FieldType,
    has_decimals: bool,
    (is_unsigned, is_zerofill): (bool, bool),
) {
    let is_float = matches!(sql_type, FieldType::Float | FieldType::Double);
    for (warns, text) in [
        (is_float && has_decimals, ER_WARN_DEPRECATED_FLOAT_DIGITS),
        (
            is_unsigned && (is_float || sql_type == FieldType::Newdecimal),
            ER_WARN_DEPRECATED_FLOAT_UNSIGNED,
        ),
        (is_zerofill && sql_type != FieldType::Year, ER_WARN_DEPRECATED_ZEROFILL),
    ] {
        if warns {
            let text = text_in(text, thd.message_language);
            thd.push_warning_text(Severity::Warning, ER_WARN_DEPRECATED_SYNTAX_NO_REPLACEMENT, text.into());
        }
    }
}

/// The tables that the new foreign keys refer to
pub(crate) fn new_parents(alter_info: &AlterInfo) -> Vec<TableName> {
    let keys = alter_info.key_list.iter().filter_map(|key| key.foreign.as_ref());
    let parents = keys.map(|fk| TableName {
        db: fk.ref_db.clone(),
        table_name: fk.ref_table.clone(),
    });
    parents.collect()
}

/// `mysql_create_table`; the caller commits.
pub fn mysql_create_table(
    thd: &mut Thd,
    table: &TableName,
    create_info: &mut CreateInfo,
    alter_info: &mut AlterInfo,
    items: &mut StatementItems,
    if_not_exists: bool,
) -> Result<(), Reported> {
    let hton = create_info.hton().clone();
    if alter_info.flags & ANY_ENGINE_ATTRIBUTE != 0 && hton.flags() & HTON_SUPPORTS_ENGINE_ATTRIBUTE == 0 {
        return Err(thd.my_error(ER_ENGINE_ATTRIBUTE_NOT_SUPPORTED, &[hton.name().into()]));
    }
    let is_temporary = create_info.is_temporary();
    if !is_temporary {
        let exists = lock_new_table_name(thd, table)?;
        if !exists {
            lock_tablespaces_of(thd, &[], named_tablespaces(create_info))?;
        }
        if !exists && hton.flags() & HTON_SUPPORTS_FOREIGN_KEYS != 0 {
            let of_parents = match create_info.select_field_count {
                0 => MdlType::Exclusive,
                _ => MdlType::SharedUpgradable,
            };
            let parents = new_parents(alter_info);
            lock_fk_tables_and_parents(thd, std::slice::from_ref(table), parents, of_parents)?;
        }
    }
    prepare_check_constraints(thd, table, alter_info, items, 0)?;
    if !thd.variables.explicit_defaults_for_timestamp && create_info.select_field_count == 0 {
        promote_first_timestamp_column(&mut alter_info.create_list);
    }
    let is_pk_generated = generate_invisible_primary_key(thd, create_info, alter_info)?;
    // mysql_create_table_no_lock
    let Some(schema) = DictionaryClient::acquire_schema(thd, &table.db)? else {
        return Err(thd.my_error(ER_BAD_DB_ERROR, &[(&table.db).into()]));
    };
    prepare_encryption(thd, &schema, create_info)?;
    check_engine(thd, create_info)?;
    set_table_default_charset(thd, create_info, &schema)?;
    if table_exists(thd, table, is_temporary)? {
        if !if_not_exists {
            return Err(thd.my_error(ER_TABLE_EXISTS_ERROR, &[(&table.table_name).into()]));
        }
        thd.push_warning(Severity::Note, ER_TABLE_EXISTS_ERROR, &[(&table.table_name).into()]);
        statement_log::is_not_atomic(thd);
        return Ok(());
    }
    if let Some(info) = &mut create_info.part_info {
        if is_temporary {
            return Err(thd.my_error(ER_PARTITION_NO_TEMPORARY, &[]));
        }
        let engine_is_set = create_info.info.used_fields & HA_CREATE_USED_ENGINE != 0;
        check_partition_info(thd, info, hton.name(), engine_is_set)?;
        if !hton.can_partition() {
            return Err(thd.my_error(ER_CHECK_NOT_IMPLEMENTED, &["native partitioning".into()]));
        }
    }
    let file = hton.create_handler(create_info.part_info.is_some());
    let select_field_count = create_info.select_field_count;
    let mut prepare = Prepare {
        db: &table.db,
        table_name: &table.table_name,
        create_info,
        alter_info,
        items,
        file: &*file,
        select_field_count,
        is_alter: false,
    };
    let is_system = thd.is_bootstrap_system_thread() || is_dd_table(&table.db, &table.table_name);
    if is_system {
        thd.push_internal_handler(Box::new(KeyLengthErrorHandler));
    }
    let keys = prepare.prepare(thd);
    if is_system {
        thd.pop_internal_handler();
    }
    let keys = keys?;
    let flags = file.table_flags(thd);
    let columns = &prepare.alter_info.create_list;
    let unsupported = match () {
        () if flags & HA_GENERATED_COLUMNS == 0 && columns.iter().any(|c| c.gcol_info.is_some()) => {
            Some(ER_UNSUPPORTED_ACTION_ON_GENERATED_COLUMN)
        }
        () if flags & HA_SUPPORTS_DEFAULT_EXPRESSION == 0 && columns.iter().any(|c| c.default_val_expr.is_some()) => {
            Some(ER_UNSUPPORTED_ACTION_ON_DEFAULT_VAL_GENERATED)
        }
        () => None,
    };
    if let Some(code) = unsupported {
        return Err(thd.my_error(code, &["Specified storage engine".into()]));
    }
    let foreign_keys = prepare.prepare_foreign_keys(thd, &keys, Vec::new(), None, 0)?;
    prepare.finish(thd)?;
    thd.enter_stage(stage_creating_table);
    ignore_directories(thd, create_info);
    if !is_temporary {
        check_constraint_names(thd, &schema, alter_info, &foreign_keys, dd::INVALID_OBJECT_ID)?;
    }
    let def = table_definition(
        thd,
        &schema,
        table,
        create_info,
        alter_info,
        items,
        &keys,
        &foreign_keys,
        &*file,
        Vec::new(),
    )?;
    create_from_definition(thd, table, &create_info.info, &hton, def)?;
    if hton.flags() & HTON_SUPPORTS_FOREIGN_KEYS != 0
        && !is_temporary
        && !is_dd_table(&table.db, &table.table_name)
        && let Some(made) = DictionaryClient::acquire_table(thd, &table.db, &table.table_name)?
    {
        adjust_fk_children_after_parent_def_change(thd, table, &made, None)?;
    }
    if is_pk_generated && select_field_count == 0 {
        statement_log::write_as_created(thd, table, create_info)?;
    }
    Ok(())
}

/// The part of `mysql_create_table_no_lock` about ENCRYPTION.
pub(super) fn prepare_encryption(thd: &mut Thd, schema: &Schema, create_info: &mut CreateInfo) -> Result<(), Reported> {
    let has_clause = !create_info.info.encrypt_type.is_empty();
    if create_info.is_temporary() {
        let code = match () {
            () if has_clause => ER_CANNOT_USE_ENCRYPTION_CLAUSE,
            () if create_info.info.autoextend_size > 0 => ER_CANNOT_USE_AUTOEXTEND_SIZE_CLAUSE,
            () => return Ok(()),
        };
        return Err(thd.my_error(code, &["temporary".into()]));
    }
    let default = schema.default_encryption == EnumEncryptionType::Yes;
    if !has_clause && default {
        create_info.info.encrypt_type = b"Y".to_vec();
    }
    let value = &create_info.info.encrypt_type;
    let requested = !value.is_empty() && !value.eq_ignore_ascii_case(b"n");
    // `validate_table_encryption`. shortcut: no tablespace that tables share is encrypted, until there is a keyring.
    let space = create_info.info.tablespace.as_deref();
    let is_shared = space.is_some_and(|name| !name.is_empty() && name != "innodb_file_per_table");
    if requested && is_shared && create_info.hton().name() == "InnoDB" {
        let args = ["'encrypted'".into(), "'unencrypted'".into()];
        return Err(thd.my_error(ER_INVALID_ENCRYPTION_REQUEST, &args));
    }
    if (has_clause || create_info.info.tablespace.is_some()) && default != requested {
        if GLOBAL.table_encryption_privilege_check.get() {
            if !thd.security_ctx.has_global_grant("TABLE_ENCRYPTION_ADMIN") {
                return Err(thd.my_error(ER_CANNOT_SET_TABLE_ENCRYPTION, &[]));
            }
        } else if default {
            thd.push_warning(Severity::Warning, WARN_UNENCRYPTED_TABLE_IN_ENCRYPTED_DB, &[]);
        }
    }
    Ok(())
}

/// `check_engine`
pub(super) fn check_engine(thd: &mut Thd, create_info: &CreateInfo) -> Result<(), Reported> {
    let flags = create_info.hton().flags();
    let secondary = flags & (HTON_SUPPORTS_SECONDARY_ENGINE | HTON_IS_SECONDARY_ENGINE) != 0;
    if create_info.uses(HA_CREATE_USED_SECONDARY_ENGINE) && !secondary {
        return Err(thd.my_error(ER_CHECK_NOT_IMPLEMENTED, &["SECONDARY_ENGINE".into()]));
    }
    let encrypted = !matches!(&create_info.info.encrypt_type[..], b"" | b"n" | b"N");
    if encrypted && flags & HTON_SUPPORTS_TABLE_ENCRYPTION == 0 {
        return Err(thd.my_error(ER_CHECK_NOT_IMPLEMENTED, &["ENCRYPTION".into()]));
    }
    Ok(())
}

/// `validate_tablespace_name`
pub(super) fn validate_tablespace_name(
    thd: &mut Thd,
    name: Option<&str>,
    hton: &Arc<dyn Handlerton>,
) -> Result<(), Reported> {
    let Some(name) = name else { return Ok(()) };
    check_ident_length(thd, name)?;
    if name.is_empty() || !hton.is_valid_tablespace_name(thd, None, name) {
        return Err(thd.my_error(ER_WRONG_TABLESPACE_NAME, &[name.into()]));
    }
    Ok(())
}

/// `fill_partition_tablespace_names`, and the tablespace of the table
pub(super) fn named_tablespaces(create_info: &CreateInfo) -> Vec<String> {
    let parts = create_info.part_info.iter().flat_map(|info| &info.partitions);
    let parts = parts.flat_map(|p| std::iter::once(p).chain(&p.subpartitions));
    let names = parts.filter_map(|p| p.tablespace_name.clone());
    names.chain(create_info.info.tablespace.clone()).collect()
}

/// `validate_partition_tablespace_names`
pub(super) fn validate_partition_tablespace_names(
    thd: &mut Thd,
    info: &PartitionInfo,
    hton: &Arc<dyn Handlerton>,
) -> Result<(), Reported> {
    for part in &info.partitions {
        for element in std::iter::once(part).chain(&part.subpartitions) {
            validate_tablespace_name(thd, element.tablespace_name.as_deref(), hton)?;
        }
    }
    Ok(())
}

/// `set_table_default_charset`
fn set_table_default_charset(thd: &mut Thd, create_info: &mut CreateInfo, schema: &Schema) -> Result<(), Reported> {
    let uses_charset = create_info.uses(HA_CREATE_USED_DEFAULT_CHARSET);
    let uses_collation = create_info.uses(HA_CREATE_USED_DEFAULT_COLLATE);
    let info = &mut create_info.info;
    match info.default_table_charset {
        None => info.default_table_charset = Some(dd::dd_schema::get_default_db_collation(thd, schema)?),
        Some(cs) if uses_charset && !uses_collation && cs == my_charset_utf8mb4_0900_ai_ci => {
            let default: CollationId = thd.variables.default_collation_for_utf8mb4;
            info.default_table_charset = default.get().or(Some(cs));
            if info.table_charset.is_some() {
                info.table_charset = info.default_table_charset;
            }
        }
        Some(_) => {}
    }
    Ok(())
}

/// `check_if_table_exists`: a table or a view of the name; for a temporary table another temporary one.
pub(crate) fn table_exists(thd: &mut Thd, table: &TableName, is_temporary: bool) -> Result<bool, Reported> {
    if is_temporary {
        return Ok(find_temporary_table(thd, &table.db, &table.table_name).is_some());
    }
    let found = DictionaryClient::acquire_abstract_table(thd, &table.db, &table.table_name)?;
    Ok(matches!(found, Some(AbstractTable::Table(_) | AbstractTable::View(_))))
}

/// `NO_DIR_IN_CREATE`
fn ignore_directories(thd: &mut Thd, create_info: &mut CreateInfo) {
    if thd.variables.sql_mode & MODE_NO_DIR_IN_CREATE == 0 {
        return;
    }
    let info = &mut create_info.info;
    for (name, option) in [
        (&mut info.data_file_name, "DATA DIRECTORY"),
        (&mut info.index_file_name, "INDEX DIRECTORY"),
    ] {
        if name.take().is_some() {
            thd.push_warning(Severity::Warning, WARN_OPTION_IGNORED, &[option.into()]);
        }
    }
}

/// `engine_supports_provided_srs_id`: an engine that knows planes only gets no column of a system on the globe.
fn engine_supports_provided_srs_id(thd: &mut Thd, fields: &[CreateField], file: &dyn Handler) -> Result<(), Reported> {
    if file.table_flags(thd) & HA_SUPPORTS_GEOGRAPHIC_GEOMETRY_COLUMN != 0 {
        return Ok(());
    }
    for srid in fields.iter().filter_map(|field| field.srid).filter(|&srid| srid != 0) {
        if crate::sql_cmd_srs::acquire(thd, srid)?.is_some_and(|srs| srs.is_geographic) {
            let what = "geographic spatial reference systems";
            return Err(thd.my_error(ER_CHECK_NOT_IMPLEMENTED, &[what.into()]));
        }
    }
    Ok(())
}

/// `dd::create_table`: the dictionary's object of the table that the statement describes. `old_checks` are those that ALTER TABLE
/// leaves as they are.
#[allow(clippy::too_many_arguments)]
pub(super) fn table_definition(
    thd: &mut Thd,
    schema: &Schema,
    table: &TableName,
    create_info: &CreateInfo,
    alter_info: &AlterInfo,
    items: &mut StatementItems,
    keys: &[Key],
    foreign_keys: &[ForeignKeySpec],
    file: &dyn Handler,
    old_checks: Vec<dd_table::CheckConstraintSpec>,
) -> Result<Table, Reported> {
    let hton = create_info.hton().clone();
    let is_temporary = create_info.is_temporary();
    let new_checks = alter_info.check_constraint_spec_list.iter();
    let mut checks = old_checks;
    checks.extend(new_checks.map(|check| dd_table::CheckConstraintSpec {
        name: check.name.clone(),
        check_expr: items.print(thd, check.check_expr),
        is_enforced: check.is_enforced,
    }));
    // An engine is asked about the keys of a table.
    let mut asked = TableShare::new(hton.clone());
    asked.keys = keys.to_vec();
    let info = CreateTable {
        table_name: &table.table_name,
        create_info: &create_info.info,
        stats_auto_recalc: create_info.stats_auto_recalc,
        storage_media: create_info.storage_media,
        secondary_load: create_info.secondary_load,
        is_hidden: false,
        is_temporary,
        real_row_type: file.get_real_row_type(&create_info.info),
        fields: &alter_info.create_list,
        keys,
        keys_disabled: false,
        foreign_keys,
        check_constraints: &checks,
        engine: &*hton,
        index_flags: &|key, part| file.index_flags(&asked, key, part, false),
    };
    engine_supports_provided_srs_id(thd, &alter_info.create_list, file)?;
    let mut def = dd_table::create_table(thd, schema, &info)?;
    let now = my_time_t_to_ull_datetime(thd.start_time / 1_000_000);
    (def.created, def.last_altered) = (now, now);
    let checks = alter_info.check_constraint_spec_list.iter();
    let checks: Vec<_> = checks.map(|c| (c.name.clone(), c.check_expr)).collect();
    items.resolve_generators(thd, &alter_info.create_list, &alter_info.generators, &checks)?;
    for key in &alter_info.key_list {
        let expressions = key.columns.iter().filter_map(|c| c.expression);
        let used: Vec<_> = expressions.flat_map(|e| items.columns(e)).collect();
        let is_used = |c: &CreateField| used.iter().any(|name| same_ident(name, &c.field_name));
        let numbered = |c: &&CreateField| c.auto_flags & NEXT_NUMBER != 0;
        if alter_info.create_list.iter().filter(numbered).any(is_used) {
            let name = key.name.as_deref().unwrap_or_default();
            return Err(thd.my_error(ER_FUNCTIONAL_INDEX_REF_AUTO_INCREMENT, &[name.into()]));
        }
    }
    if let Some(info) = &create_info.part_info {
        if !def.foreign_keys.is_empty() {
            return Err(thd.my_error(ER_FOREIGN_KEY_ON_PARTITIONED, &[]));
        }
        store_partitioning(thd, &mut def, &schema.name, &hton, info)?;
    }
    Ok(def)
}

/// Stores the object and makes the table in its engine. An engine that cannot take it back has the object committed first.
pub(super) fn create_from_definition(
    thd: &mut Thd,
    table: &TableName,
    create_info: &HaCreateInfo,
    hton: &Arc<dyn Handlerton>,
    def: Table,
) -> Result<(), Reported> {
    if def.is_temporary {
        let path = temporary_path(thd);
        let made = create_temporary_table(thd, table, &path, create_info, hton, def)?;
        thd.temp_tables_stmt |= session::CREATED_TEMP_TABLE;
        thd.slot::<TemporaryTables>().tables.insert(0, made);
        return Ok(());
    }
    let path = build_table_filename(&table.db, &table.table_name, "", 0);
    if path.len() > FN_REFLEN {
        return Err(thd.my_error(ER_IDENT_CAUSES_TOO_LONG_PATH, &[FN_REFLEN.into(), (&path).into()]));
    }
    let is_atomic = hton.flags() & HTON_SUPPORTS_ATOMIC_DDL != 0;
    let id = DictionaryClient::store(thd, Arc::new(def))?;
    if !is_atomic {
        DictionaryClient::commit_modified_objects(thd)?;
    }
    let stored = DictionaryClient::acquire_table(thd, &table.db, &table.table_name)?;
    let mut def = Table::clone(&stored.expect("it has just been stored"));
    let created = ha_create_table(thd, &path, &table.db, create_info, hton, &mut def);
    match created {
        Ok(()) => DictionaryClient::update(thd, Arc::new(def)),
        Err(reported) => {
            if !is_atomic {
                DictionaryClient::drop(thd, Kind::AbstractTable, id);
                let _ = DictionaryClient::commit_modified_objects(thd);
            }
            return Err(reported);
        }
    }
    Ok(())
}

/// Where the next temporary table of the session has its file.
pub(super) fn temporary_path(thd: &mut Thd) -> String {
    let number = thd.slot::<TemporaryTables>().number;
    thd.slot::<TemporaryTables>().number += 1;
    build_tmptable_filename(thd.shared.thread_id, number)
}

/// A temporary table lies in no dictionary, and is open until it is dropped.
pub(super) fn create_temporary_table(
    thd: &mut Thd,
    table: &TableName,
    path: &str,
    create_info: &HaCreateInfo,
    hton: &Arc<dyn Handlerton>,
    mut def: Table,
) -> Result<TemporaryTable, Reported> {
    ha_create_table(thd, path, &table.db, create_info, hton, &mut def)?;
    def.name.clone_from(&table.table_name);
    let whole = Arc::new(def.clone());
    let how = dd::dd_table_share::OpenAs {
        category: TableCategory::Temporary,
        tmp_table: if hton.create_handler(false).table_flags(thd) & HA_NO_TRANSACTIONS != 0 {
            TmpTableType::NonTransactional
        } else {
            TmpTableType::Transactional
        },
        ..open_as(&table.db, &table.table_name, path)
    };
    let share = dd::dd_table_share::open_table_def(thd, &whole, &how, hton.clone())?;
    let share = Arc::new(set_base_columns(thd, share)?);
    let mut open = handler::Table::open(thd, share.clone(), HA_OPEN_TMP_TABLE)?;
    open_generators(thd, &mut open)?;
    thd.thread_specific_used = true;
    Ok(TemporaryTable {
        share,
        tmp_table_def: def,
        table: Some(open),
        binlog_drop: statement_log::logs_temporary(thd),
    })
}
