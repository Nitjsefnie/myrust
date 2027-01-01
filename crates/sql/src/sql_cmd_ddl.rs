// Copyright (c) 2016, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/sql_cmd_ddl.cc, sql/sql_cmd_ddl_table.cc, sql/sql_parse.cc (the DDL of mysql_execute_command).

//! The statements that change the dictionary, each handed to its function.

use crate::sql_parse::Params;
use crate::{sp, sql_db, sql_table, sql_view};
use auth::{CheckDb, check_access};
use dd::{DictionaryClient, EnumRoutineType, EnumSecurityType, EnumSqlDataAccess, Routine};
use errors::{
    ER_BAD_DB_ERROR, ER_CANNOT_CONVERT_STRING, ER_INVALID_CHARACTER_STRING, ER_LANGUAGE_COMPONENT_NOT_AVAILABLE,
};
use parser::{AlterRoutine, CreateLibrary, EnumSpType, LexString, SpChistics, Statement};
use session::auth_acls::CREATE_PROC_ACL;
use session::{Reported, Severity, Sqlcom, Thd};
use strings::{
    convert_to_printable, copy_and_convert, my_charset_bin, my_charset_utf8mb3_general_ci,
    my_charset_utf8mb4_0900_ai_ci,
};

/// `lex->sql_command` of a statement that [`execute`] runs; `None` for all others.
pub fn sql_command(statement: &Statement) -> Option<Sqlcom> {
    Some(match statement {
        Statement::CreateDatabase { .. } => Sqlcom::CreateDb,
        Statement::AlterDatabase { .. } => Sqlcom::AlterDb,
        Statement::DropDatabase { .. } => Sqlcom::DropDb,
        Statement::ChangeDb { .. } => Sqlcom::ChangeDb,
        Statement::DropTable { .. } => Sqlcom::DropTable,
        Statement::CreateTable(_) => Sqlcom::CreateTable,
        Statement::RenameTable(_) => Sqlcom::RenameTable,
        Statement::AlterTable(_) => Sqlcom::AlterTable,
        Statement::CreateIndex(_) => Sqlcom::CreateIndex,
        Statement::DropIndex(_) => Sqlcom::DropIndex,
        Statement::TruncateTable(_) => Sqlcom::Truncate,
        Statement::CreateView(_) => Sqlcom::CreateView,
        Statement::DropView { .. } => Sqlcom::DropView,
        Statement::CreateLibrary(_) => Sqlcom::CreateLibrary,
        Statement::AlterLibrary { .. } => Sqlcom::AlterLibrary,
        Statement::DropLibrary { .. } => Sqlcom::DropLibrary,
        _ => return None,
    })
}

/// Runs the statement, which answers with an OK. `text` is the one in which the positions of the tree count.
pub fn execute(thd: &mut Thd, text: &[u8], statement: Statement, params: Params) -> Result<(), Reported> {
    // What is wrong with a value is an error in strict mode for those that make or change columns.
    let makes_columns = matches!(
        statement,
        Statement::CreateTable(_) | Statement::AlterTable(_) | Statement::CreateIndex(_) | Statement::DropIndex(_)
    );
    thd.strict_error_handler = makes_columns && thd.is_strict_mode();
    let done = execute_command(thd, text, statement, params);
    thd.strict_error_handler = false;
    done
}

fn execute_command(thd: &mut Thd, text: &[u8], statement: Statement, params: Params) -> Result<(), Reported> {
    crate::auth::precheck::check_ddl(thd, &statement)?;
    match statement {
        Statement::CreateDatabase {
            if_not_exists,
            name,
            options,
        } => sql_db::create_database(thd, if_not_exists, &name, &options),
        Statement::AlterDatabase { name, options } => sql_db::alter_database(thd, name.as_ref(), &options),
        Statement::DropDatabase { drop_if_exists, name } => sql_db::drop_database(thd, drop_if_exists, &name),
        Statement::ChangeDb { db } => change_db(thd, &db),
        Statement::DropTable {
            drop_temporary,
            drop_if_exists,
            tables,
        } => {
            let how = sql_table::DropTables {
                if_exists: drop_if_exists,
                drop_temporary,
                drop_database: false,
            };
            sql_table::mysql_rm_table(thd, &tables, how)
        }
        Statement::CreateTable(stmt) => sql_table::create_table(thd, text, *stmt, params),
        Statement::RenameTable(pairs) => sql_table::mysql_rename_tables(thd, &pairs),
        Statement::AlterTable(stmt) => sql_table::alter_table(thd, text, *stmt),
        Statement::CreateIndex(stmt) => sql_table::create_index(thd, text, *stmt),
        Statement::DropIndex(stmt) => sql_table::drop_index(thd, text, *stmt),
        Statement::TruncateTable(table) => sql_table::truncate_table(thd, &table),
        Statement::CreateView(stmt) => sql_view::create_view(thd, text, *stmt),
        Statement::DropView { drop_if_exists, tables } => sql_view::drop_view(thd, drop_if_exists, &tables),
        Statement::CreateLibrary(library) => create_library(thd, *library),
        Statement::AlterLibrary { name, comment } => {
            let chistics = Box::new(SpChistics {
                comment: Some(comment),
                ..Default::default()
            });
            let type_ = EnumSpType::Library;
            sp::alter_routine(thd, &AlterRoutine { type_, name, chistics })
        }
        Statement::DropLibrary { if_exists, name } => sp::drop_routine(thd, EnumSpType::Library, if_exists, &name),
        _ => unreachable!("`sql_command` knows only the ones above"),
    }
}

fn change_db(thd: &mut Thd, db: &LexString) -> Result<(), Reported> {
    sql_db::mysql_change_db(thd, db, false)?;
    thd.my_ok(0, 0, b"");
    Ok(())
}

/// `Sql_cmd_create_library::execute`. No component knows a language: the text is kept as it is.
fn create_library(thd: &mut Thd, library: CreateLibrary) -> Result<(), Reported> {
    let type_ = EnumSpType::Library;
    let db = sp::database_of(thd, &library.name)?;
    let name = text(&library.name.name);
    check_access(thd, CREATE_PROC_ACL, CheckDb::Name(db.as_bytes()), false)?;
    thd.push_warning(Severity::Warning, ER_LANGUAGE_COMPONENT_NOT_AVAILABLE, &[]);
    let (mut definition, mut definition_utf8) = (library.source_code.to_vec(), Vec::new());
    let mut collation = &my_charset_bin;
    if !library.is_binary {
        collation = &my_charset_utf8mb4_0900_ai_ci;
        let client = thd.variables.character_set_client.get().unwrap_or(collation);
        definition.clear();
        copy_and_convert(&mut definition, collation, &library.source_code, client);
        if copy_and_convert(
            &mut definition_utf8,
            my_charset_utf8mb3_general_ci,
            &definition,
            collation,
        ) > 0
        {
            let shown = convert_to_printable(32, &definition, collation, 6);
            let args = [(&shown).into(), collation.csname.into(), "utf8mb3".into()];
            let text = session::message(ER_CANNOT_CONVERT_STRING, thd.message_language, &args);
            thd.push_warning_text(Severity::Warning, ER_INVALID_CHARACTER_STRING, text);
        }
    }
    if sp::is_there_already(thd, type_, &db, &name, library.if_not_exists)? {
        return Ok(());
    }
    let comment = library.comment.as_deref().unwrap_or_default();
    sp::check_comment(thd, "stored routine", &format!("{db}.{name}"), comment)?;
    let Some(schema) = DictionaryClient::acquire_schema(thd, &db)? else {
        return Err(thd.my_error(ER_BAD_DB_ERROR, &[(&db).into()]));
    };
    let now = dd::utils::my_time_t_to_ull_datetime(thd.start_time / 1_000_000);
    let definer = thd.security_ctx.priv_id();
    let routine = Routine {
        name,
        schema_ref: db.clone(),
        routine_type: EnumRoutineType::Library,
        sql_data_access: EnumSqlDataAccess::ContainsSql,
        security_type: EnumSecurityType::Invoker,
        sql_mode: thd.variables.sql_mode,
        created: now,
        last_altered: now,
        definition,
        definition_utf8: text(&definition_utf8),
        definer_user: text(definer.user.as_ref()),
        definer_host: text(definer.host.as_ref()),
        comment: text(comment),
        external_language: text(&library.language.to_ascii_uppercase()),
        client_collation_id: collation.number.into(),
        schema_id: schema.id,
        ..Routine::default()
    };
    let before_name = (library.if_not_exists, library.name.db.is_some());
    sp::store_routine(thd, type_, db, routine, before_name)
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}
