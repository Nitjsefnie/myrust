// Copyright (c) 2016, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/sql_cmd_ddl.cc, sql/sql_cmd_ddl_table.cc, sql/sql_parse.cc (the DDL of mysql_execute_command).

//! The statements that change the dictionary, each handed to its function.

use crate::{sql_db, sql_table};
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
        _ => return None,
    })
}

/// Runs the statement, which answers with an OK. `text` is the one in which the positions of the tree count.
pub fn execute(thd: &mut Thd, _text: &[u8], statement: Statement) -> Result<(), Reported> {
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
        _ => unreachable!("`sql_command` knows only the ones above"),
    }
}

fn change_db(thd: &mut Thd, db: &LexString) -> Result<(), Reported> {
    sql_db::mysql_change_db(thd, db, false)?;
    thd.my_ok(0, 0, b"");
    Ok(())
}
