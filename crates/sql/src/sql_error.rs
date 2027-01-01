// Copyright (c) 1995, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/sql_error.cc (mysqld_show_warnings).

//! SHOW WARNINGS and SHOW ERRORS.

use crate::sql_parse::{Command, Params};
use handler::FieldType;
use item::{Items, OpenTables};
use parser::PtLimitClause;
use protocol::{SEND_EOF, SEND_NUM_ROWS, SendField};
use query::{HA_POS_ERROR, Lex, ParseContext, Resolver};
use session::{Reported, Severity, SqlCondition, Thd};
use strings::my_charset_utf8mb3_general_ci;

const NOT_NULL_FLAG: u32 = 1;
const UNSIGNED_FLAG: u32 = 32;
const BINARY_FLAG: u32 = 128;
/// `MYSQL_ERRMSG_SIZE`
const MYSQL_ERRMSG_SIZE: u32 = 512;

/// LIMIT of a SHOW statement: how many rows are passed over, and the number of the last one
pub fn limits(thd: &mut Thd, limit: Option<Box<PtLimitClause>>, params: Params) -> Result<(u64, u64), Reported> {
    let Some(limit) = limit else {
        return Ok((0, HA_POS_ERROR));
    };
    let (mut items, mut tables) = (Items::default(), OpenTables::default());
    let mut lex = Lex {
        param_positions: params.list,
        param_values: params.values,
        ..Lex::default()
    };
    let mut resolver = Resolver {
        thd,
        items: &mut items,
        tables: &mut tables,
        lex: &mut lex,
    };
    let block = resolver.new_top_level_query()?;
    resolver.contextualize_limit(&mut ParseContext::new(block), *limit)?;
    resolver.resolve_limits(block)?;
    let unit = resolver.lex.unit.expect("a query was made");
    resolver.set_limit(unit, block)?;
    Ok((lex[unit].offset_limit_cnt, lex[unit].select_limit_cnt))
}

pub fn show_warnings(command: Command, limit: Option<Box<PtLimitClause>>, only_errors: bool) -> Result<(), Reported> {
    let Command { thd, protocol, .. } = command;
    let (offset, end) = limits(thd, limit, Params::default())?;
    let text = |name, length| SendField {
        db_name: b"",
        table_name: b"",
        org_table_name: b"",
        col_name: name,
        org_col_name: b"",
        length,
        flags: NOT_NULL_FLAG,
        decimals: 31,
        field_type: FieldType::VarString,
    };
    let code = SendField {
        flags: NOT_NULL_FLAG | UNSIGNED_FLAG | BINARY_FLAG,
        decimals: 0,
        field_type: FieldType::Long,
        ..text(b"Code", 5)
    };
    let utf8 = my_charset_utf8mb3_general_ci;
    let columns = [
        (text(b"Level", 7 * utf8.mbmaxlen), utf8),
        (code, strings::my_charset_bin),
        (text(b"Message", MYSQL_ERRMSG_SIZE * utf8.mbmaxlen), utf8),
    ];
    // They stay: `SHOW WARNINGS` twice shows the same.
    let conditions: Vec<SqlCondition> = thd.da().conditions.clone();
    protocol.send_result_metadata(thd, columns.into_iter(), SEND_NUM_ROWS | SEND_EOF)?;
    let shown = conditions
        .iter()
        .filter(|c| !only_errors || c.severity == Severity::Error);
    for condition in shown.take(end as usize).skip(offset as usize) {
        protocol.start_row();
        let level = match condition.severity {
            Severity::Note => "Note",
            Severity::Warning => "Warning",
            Severity::Error => "Error",
        };
        protocol.store_string(level.as_bytes(), utf8);
        protocol.store_long(condition.mysql_errno.into(), 0);
        protocol.store_string(&condition.message_text, utf8);
        protocol.end_row(thd)?;
    }
    thd.my_eof();
    Ok(())
}
