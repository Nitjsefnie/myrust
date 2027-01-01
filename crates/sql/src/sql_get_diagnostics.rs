// Copyright (c) 2010, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/sql_get_diagnostics.cc.

//! GET DIAGNOSTICS.

use crate::sp_head::set_user_variable;
use crate::sp_rcontext::set_sp_variable;
use crate::sql_parse::Command;
use errors::*;
use item::{Derivation, Item, Items, OpenTables, SpFrame};
use parser::{ConditionItemName, DiagnosticsInformation, DiagnosticsTarget, GetDiagnostics};
use query::{Lex, ParseContext, Resolver};
use session::{DiagnosticsArea, OkStatus, Reported, SqlCondition, Sqlcom, Thd};
use std::sync::Arc;

/// `Sql_cmd_get_diagnostics::execute`
pub fn execute(command: Command, get: GetDiagnostics) -> Result<(), Reported> {
    let Command { thd, text, .. } = command;
    let of_statement = match get.is_stacked {
        true => thd.stacked_da().clone(),
        false => thd.da().clone(),
    };
    // What goes wrong here is not told in what is read.
    thd.push_diagnostics_area(DiagnosticsArea::default());
    let handler_runs = SpFrame::of(thd).is_some_and(|frame| !frame.raised.borrow().is_empty());
    let done = if get.is_stacked && !handler_runs {
        let error = thd.my_error(ER_GET_STACKED_DA_WITHOUT_ACTIVE_HANDLER, &[]);
        thd.is_fatal_error = true;
        Err(error)
    } else {
        aggregate(thd, text, get.information, &of_statement)
    };
    let da = thd.pop_diagnostics_area();
    let Some(error) = da.error().filter(|_| done.is_err()) else {
        thd.da().set_ok_status(OkStatus::default());
        return Ok(());
    };
    if thd.is_fatal_error {
        thd.da().set_error_status(error.clone());
        return done;
    }
    // It is a condition of the statement before now, and no error of this one.
    let max = thd.variables.max_error_count;
    thd.da().push_condition(error.clone(), max);
    thd.da().set_ok_status(OkStatus::default());
    Ok(())
}

fn aggregate(
    thd: &mut Thd,
    text: Arc<[u8]>,
    information: DiagnosticsInformation,
    da: &DiagnosticsArea,
) -> Result<(), Reported> {
    match information {
        DiagnosticsInformation::Statement(list) => {
            for (target, is_row_count) in list {
                let value = match is_row_count {
                    true => Item::int(thd.row_count_func, false, 21),
                    false => Item::int(da.conditions.len() as i64, true, 21),
                };
                assign(thd, &target, value)?;
            }
        }
        DiagnosticsInformation::Condition { number, items: list } => {
            let (mut items, mut tables) = (Items::default(), OpenTables::default());
            let mut lex = Lex {
                text,
                sql_command: Sqlcom::GetDiagnostics,
                ..Default::default()
            };
            let mut r = Resolver {
                thd: &mut *thd,
                items: &mut items,
                tables: &mut tables,
                lex: &mut lex,
            };
            let block = r.new_top_level_query()?;
            let mut number = r.itemize(&mut ParseContext::new(block), number)?;
            r.fix_fields(&mut number)?;
            let number = r.eval(|cx| cx.val_int(number))?.unwrap_or(0);
            let condition = usize::try_from(number - 1).ok().and_then(|n| da.conditions.get(n));
            let Some(condition) = condition else {
                return Err(thd.my_error(ER_DA_INVALID_CONDITION_NUMBER, &[]));
            };
            for (target, name) in list {
                assign(thd, &target, value_of(condition, name))?;
            }
        }
    }
    Ok(())
}

fn assign(thd: &mut Thd, target: &DiagnosticsTarget, value: Item) -> Result<(), Reported> {
    match target {
        DiagnosticsTarget::UserVar(name) => set_user_variable(thd, name, value),
        DiagnosticsTarget::SpVar(offset) => {
            let frame = SpFrame::of(thd).expect("the variable is one of the program that runs");
            set_sp_variable(thd, &frame, *offset, value)
        }
    }
}

/// `Condition_information_item::get_value`
fn value_of(condition: &SqlCondition, name: ConditionItemName) -> Item {
    use ConditionItemName::*;
    let text = match name {
        ClassOrigin => &condition.class_origin,
        SubclassOrigin => &condition.subclass_origin,
        ConstraintCatalog => &condition.constraint_catalog,
        ConstraintSchema => &condition.constraint_schema,
        ConstraintName => &condition.constraint_name,
        CatalogName => &condition.catalog_name,
        SchemaName => &condition.schema_name,
        TableName => &condition.table_name,
        ColumnName => &condition.column_name,
        CursorName => &condition.cursor_name,
        MessageText => &condition.message_text,
        ReturnedSqlstate => &condition.sqlstate.to_vec(),
        MysqlErrno => return Item::int(condition.mysql_errno.into(), true, 21),
    };
    Item::string(
        text.clone(),
        strings::my_charset_utf8mb3_general_ci,
        Derivation::Coercible,
    )
}
