// Copyright (c) 2008, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/sql_signal.cc.

//! SIGNAL and RESIGNAL.

use crate::sql_parse::Command;
use errors::*;
use item::{ItemId, Items, OpenTables, SpFrame};
use parser::{ConditionItemName, SignalStatement, SpConditionValue};
use query::{Lex, ParseContext, Resolver};
use session::{Reported, Severity, SqlCondition, Sqlcom, Thd};
use strings::{SqlString, my_charset_utf8mb3_bin};

/// `Sql_cmd_signal::execute`, `Sql_cmd_resignal::execute`
pub fn execute(command: Command, signal: SignalStatement) -> Result<(), Reported> {
    let Command { thd, text, .. } = command;
    let (mut items, mut tables) = (Items::default(), OpenTables::default());
    let mut lex = Lex {
        text,
        sql_command: Sqlcom::Signal,
        ..Default::default()
    };
    let mut r = Resolver {
        thd,
        items: &mut items,
        tables: &mut tables,
        lex: &mut lex,
    };
    let block = r.new_top_level_query()?;
    let mut set = Vec::new();
    for (name, expr) in signal.set {
        set.push((name, r.itemize(&mut ParseContext::new(block), expr)?));
    }
    // In the order of `enum_condition_item_name`.
    set.sort_by_key(|(name, _)| *name as u8);
    match signal.is_resignal {
        false => {
            r.thd.row_count_func = 0;
            r.thd.da().reset_conditions();
            let mut condition = SqlCondition::new(0, Severity::Error, Vec::new());
            // It has the origins that it is given, none otherwise.
            condition.class_origin.clear();
            condition.subclass_origin.clear();
            eval_defaults(r.thd, signal.condition, &mut condition);
            eval_signal_informations(&mut r, set, &mut condition)?;
            let is_warning = condition.severity == Severity::Warning;
            r.thd.raise(condition);
            r.thd.check_error()?;
            debug_assert!(is_warning, "the others are errors");
            r.thd.my_ok(0, 0, b"");
            Ok(())
        }
        true => resignal(&mut r, signal.condition, set),
    }
}

fn resignal(
    r: &mut Resolver,
    condition: Option<SpConditionValue>,
    set: Vec<(ConditionItemName, ItemId)>,
) -> Result<(), Reported> {
    let frame = SpFrame::of(r.thd).filter(|frame| !frame.raised.borrow().is_empty());
    let Some(frame) = frame else {
        return Err(r.thd.my_error(ER_RESIGNAL_WITHOUT_ACTIVE_HANDLER, &[]));
    };
    let mut raised = frame.raised.borrow().last().expect("a handler runs").clone();
    // The condition goes to the statement around the handler, whose diagnostics area lies below.
    let mut of_handler = r.thd.pop_diagnostics_area();
    r.thd.da().reset_status();
    if condition.is_some() {
        raised = SqlCondition::new_with_state(
            raised.mysql_errno,
            raised.sqlstate,
            raised.severity,
            raised.message_text,
        );
    }
    eval_defaults(r.thd, condition, &mut raised);
    let done = eval_signal_informations(r, set, &mut raised);
    if done.is_ok() {
        if condition.is_some() {
            r.thd.raise(raised);
        } else {
            // It stands there already, and changes in its place.
            let da = r.thd.da();
            let old = frame
                .raised
                .borrow()
                .last()
                .map(|c| (c.mysql_errno, c.message_text.clone()));
            let same = |c: &&mut SqlCondition| Some((c.mysql_errno, c.message_text.clone())) == old;
            if let Some(place) = da.conditions.iter_mut().find(same) {
                *place = raised.clone();
            }
            if raised.severity == Severity::Error {
                da.set_error_status(raised.clone());
            }
            *frame.raised.borrow_mut().last_mut().expect("a handler runs") = raised;
        }
    }
    let error = r.thd.da().error().cloned();
    r.thd.da().reset_status();
    of_handler.reset_conditions();
    of_handler.reset_status();
    let max = r.thd.variables.max_error_count;
    of_handler.copy_conditions_from(r.thd.da(), false, max);
    if let Some(error) = error {
        of_handler.set_error_status(error);
    }
    r.thd.push_diagnostics_area(of_handler);
    r.thd.check_error()?;
    r.thd.my_ok(0, 0, b"");
    Ok(())
}

/// `eval_defaults`: number, severity and text that belong to the SQLSTATE.
fn eval_defaults(thd: &Thd, value: Option<SpConditionValue>, condition: &mut SqlCondition) {
    if let Some(SpConditionValue::Sqlstate(state)) = value {
        condition.sqlstate = state;
    }
    let (severity, code) = match &condition.sqlstate[..2] {
        b"01" => (Severity::Warning, ER_SIGNAL_WARN),
        b"02" => (Severity::Error, ER_SIGNAL_NOT_FOUND),
        _ => (Severity::Error, ER_SIGNAL_EXCEPTION),
    };
    if value.is_some() {
        (condition.severity, condition.mysql_errno) = (severity, code);
    }
    if condition.message_text.is_empty() {
        condition.message_text = errors::text_in(code, thd.message_language).into();
    }
}

/// `eval_signal_informations`
fn eval_signal_informations(
    r: &mut Resolver,
    mut set: Vec<(ConditionItemName, ItemId)>,
    condition: &mut SqlCondition,
) -> Result<(), Reported> {
    use ConditionItemName::*;
    for (_, item) in &mut set {
        r.fix_fields(item)?;
    }
    for (name, item) in set {
        let member = match name {
            ClassOrigin => &mut condition.class_origin,
            SubclassOrigin => &mut condition.subclass_origin,
            ConstraintCatalog => &mut condition.constraint_catalog,
            ConstraintSchema => &mut condition.constraint_schema,
            ConstraintName => &mut condition.constraint_name,
            CatalogName => &mut condition.catalog_name,
            SchemaName => &mut condition.schema_name,
            TableName => &mut condition.table_name,
            ColumnName => &mut condition.column_name,
            CursorName => &mut condition.cursor_name,
            MessageText => {
                condition.message_text = text_of(r, name, item, 128)?;
                continue;
            }
            MysqlErrno => {
                let (code, shown) = r.eval(|cx| {
                    let mut shown = SqlString::default();
                    let code = cx.val_int(item)?;
                    cx.val_str(item, &mut shown)?;
                    Ok((code, shown))
                })?;
                condition.mysql_errno = match code {
                    Some(code @ 1..=0xffff) => code as u32,
                    code => {
                        let shown = if code.is_none() { b"NULL" } else { shown.as_bytes() };
                        return Err(r
                            .thd
                            .my_error(ER_WRONG_VALUE_FOR_VAR, &[name.name().into(), shown.into()]));
                    }
                };
                continue;
            }
            ReturnedSqlstate => unreachable!("the grammar has no value for it"),
        };
        *member = text_of(r, name, item, 64)?;
    }
    r.thd.check_error()
}

/// `assign_condition_item`: a text of at most so many characters.
fn text_of(r: &mut Resolver, name: ConditionItemName, item: ItemId, max: usize) -> Result<Vec<u8>, Reported> {
    let name = name.name();
    let mut value = SqlString::default();
    if r.eval(|cx| cx.val_str(item, &mut value))?.is_none() {
        return Err(r.thd.my_error(ER_WRONG_VALUE_FOR_VAR, &[name.into(), "NULL".into()]));
    }
    let mut text = SqlString::default();
    text.copy_converted(value.as_bytes(), value.charset(), my_charset_utf8mb3_bin);
    let mut text = text.as_bytes().to_vec();
    if my_charset_utf8mb3_bin.numchars(&text) > max {
        if r.thd.is_strict_mode() {
            return Err(r.thd.my_error(ER_COND_ITEM_TOO_LONG, &[name.into()]));
        }
        r.thd
            .push_warning(Severity::Warning, WARN_COND_ITEM_TRUNCATED, &[name.into()]);
        text.truncate(my_charset_utf8mb3_bin.well_formed_len(&text, max).0);
    }
    Ok(text)
}
