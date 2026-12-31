// Copyright (c) 2016, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/sql_cmd_ddl.cc, sql/sql_cmd_ddl_table.cc, sql/sql_parse.cc (the DDL of mysql_execute_command).

//! The statements that change the dictionary, each handed to its function.

use crate::mdl::MdlContext;
use crate::{sql_db, sql_table, sql_view};
use parser::{LexString, Statement};
use session::{Reported, Sqlcom, Thd};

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
        _ => return None,
    })
}

/// Runs the statement, which answers with an OK. `text` is the one in which the positions of the tree count.
pub fn execute(thd: &mut Thd, text: &[u8], statement: Statement) -> Result<(), Reported> {
    // What is wrong with a value is an error in strict mode for those that make or change columns.
    let makes_columns = matches!(
        statement,
        Statement::CreateTable(_) | Statement::AlterTable(_) | Statement::CreateIndex(_) | Statement::DropIndex(_)
    );
    thd.strict_error_handler = makes_columns && thd.is_strict_mode();
    let ends_transaction = !matches!(statement, Statement::ChangeDb { .. });
    let done = execute_command(thd, text, statement);
    thd.strict_error_handler = false;
    if ends_transaction {
        MdlContext::release_transactional_locks(thd);
    } else {
        MdlContext::release_statement_locks(thd);
    }
    done
}

fn execute_command(thd: &mut Thd, text: &[u8], statement: Statement) -> Result<(), Reported> {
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
        Statement::CreateTable(stmt) => sql_table::create_table(thd, text, *stmt),
        Statement::RenameTable(pairs) => sql_table::mysql_rename_tables(thd, &pairs),
        Statement::AlterTable(stmt) => sql_table::alter_table(thd, text, *stmt),
        Statement::CreateIndex(stmt) => sql_table::create_index(thd, text, *stmt),
        Statement::DropIndex(stmt) => sql_table::drop_index(thd, text, *stmt),
        Statement::TruncateTable(table) => sql_table::truncate_table(thd, &table),
        Statement::CreateView(stmt) => sql_view::create_view(thd, text, *stmt),
        Statement::DropView { drop_if_exists, tables } => sql_view::drop_view(thd, drop_if_exists, &tables),
        _ => unreachable!("`sql_command` knows only the ones above"),
    }
}

fn change_db(thd: &mut Thd, db: &LexString) -> Result<(), Reported> {
    sql_db::mysql_change_db(thd, db, false)?;
    thd.my_ok(0, 0, b"");
    Ok(())
}
