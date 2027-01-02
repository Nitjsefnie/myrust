// Copyright (c) 2018, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, plugin/x/src/udf/*.cc.

//! The functions `mysqlx_…`, which stand in the statements that the plugin makes of documents, and which anybody may call.

use crate::document_id::IdVariables;
use crate::server::instance;
use crate::status_variables::client_of;
use errors::{ER_CANT_INITIALIZE_UDF, ER_UNKNOWN_ERROR};
use handler::ItemResult;
use item::item_udf_func::{UdfArg, UdfCall, UdfFunc, register_udf};
use session::{GLOBAL, Reported, Thd};
use strings::my_charset_bin;

const ERROR: &str = "mysqlx_error";
const GENERATE_DOCUMENT_ID: &str = "mysqlx_generate_document_id";
const GET_PREPARED_STATEMENT_ID: &str = "mysqlx_get_prepared_statement_id";
const ONE_NUMBER: &str = "Function expects only one numeric argument";

pub fn register() {
    let calls = [
        (
            GENERATE_DOCUMENT_ID,
            generate_document_id_init as fn(&mut Thd, &[UdfArg]) -> Result<(), &'static str>,
            UdfCall::Text(generate_document_id, my_charset_bin),
        ),
        (
            GET_PREPARED_STATEMENT_ID,
            one_number,
            UdfCall::Int(get_prepared_statement_id),
        ),
        (ERROR, one_number, UdfCall::Text(error, my_charset_bin)),
    ];
    for (name, init, func) in calls {
        register_udf(UdfFunc {
            name,
            init,
            func,
            nullable_by_arguments: true,
        });
    }
}

fn is_int(arg: &UdfArg) -> bool {
    arg.type_ == ItemResult::Int
}

fn one_number(_: &mut Thd, args: &[UdfArg]) -> Result<(), &'static str> {
    match args {
        [arg] if is_int(arg) => Ok(()),
        _ => Err(ONE_NUMBER),
    }
}

/// The argument of a function that takes no NULL
fn number(thd: &mut Thd, name: &str, args: &[UdfArg]) -> Result<i64, Reported> {
    let value = args.first().and_then(UdfArg::int);
    value.ok_or_else(|| thd.my_error(ER_CANT_INITIALIZE_UDF, &[name.into(), ONE_NUMBER.into()]))
}

fn error(thd: &mut Thd, args: &[UdfArg]) -> Result<Option<String>, Reported> {
    let code = number(thd, ERROR, args)? as u32;
    let code = if code == 0 { ER_UNKNOWN_ERROR } else { code };
    Err(thd.my_message(code, b"Mysqlx internal error".to_vec()))
}

fn generate_document_id_init(_: &mut Thd, args: &[UdfArg]) -> Result<(), &'static str> {
    let fits = args.iter().all(is_int);
    match args.len() {
        0 => Ok(()),
        1..=3 if fits => Ok(()),
        1 => Err("Function expects integer argument"),
        2 => Err("Function expects two integer arguments"),
        3 => Err("Function expects three integer arguments"),
        _ => Err("Function expects up to three integer arguments"),
    }
}

/// Offset, increment, and whether the document has an `_id` of its own; then it gets none.
fn generate_document_id(thd: &mut Thd, args: &[UdfArg]) -> Result<Option<String>, Reported> {
    let arg = |i: usize| args.get(i).and_then(UdfArg::int);
    if arg(2).is_some_and(|has_own| has_own != 0) {
        return Ok(None);
    }
    let variables = IdVariables {
        prefix: GLOBAL.mysqlx_document_id_unique_prefix.get() as u16,
        offset: arg(0).map_or(1, |n| n as u16),
        increment: arg(1).map_or(1, |n| n as u16),
    };
    let Some(server) = instance() else {
        return Ok(Some(String::new()));
    };
    let id = server.document_ids.read().generate(&variables);
    if let Some(session) = client_of(thd).and_then(|client| client.session()) {
        let mut ids = session.document_ids.lock();
        if ids.is_kept {
            ids.ids.push(id.clone());
        }
    }
    Ok(Some(id))
}

fn get_prepared_statement_id(thd: &mut Thd, args: &[UdfArg]) -> Result<Option<i64>, Reported> {
    let client_id = number(thd, GET_PREPARED_STATEMENT_ID, args)? as u32;
    let session = client_of(thd).and_then(|client| client.session());
    let found = session.and_then(|session| session.prepared.lock().get(&client_id).copied());
    Ok(found.map(i64::from))
}
