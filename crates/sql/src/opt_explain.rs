// Copyright (c) 2011, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/opt_explain.cc (explain_query), sql/opt_explain_traditional.cc (send_headers, flush_entry).

//! EXPLAIN SELECT with the traditional table as its answer, and the note with the query as it was understood.

use crate::sql_select::SqlCmdDml;
use errors::ER_YES;
use item::{Printer, QT_SHOW_SELECT_NUMBER, QT_TO_ARGUMENT_CHARSET};
use protocol::{Protocol, SEND_EOF, SEND_NUM_ROWS, SendField};
use query::{ExplainRow, Resolver, explain_traditional};
use session::{Reported, Severity};
use strings::{my_charset_bin, my_charset_utf8mb4_0900_ai_ci};

/// Runs the optimizer for the statement in it, but not the statement.
pub struct SqlCmdExplain(pub Box<dyn SqlCmdDml>);

impl SqlCmdDml for SqlCmdExplain {
    fn is_data_change_stmt(&self) -> bool {
        false
    }

    fn prepare_inner(&mut self, r: &mut Resolver) -> Result<(), Reported> {
        r.lex.is_explain = true;
        self.0.prepare_inner(r)
    }

    fn execute_inner(&mut self, r: &mut Resolver, protocol: &mut Protocol) -> Result<(), Reported> {
        let unit = r.lex.unit.expect("a query was made");
        r.optimize_expression(unit)?;
        let rows = explain_traditional(r.lex, r.items, r.tables);
        send(r, protocol, &rows)?;
        let mut text = Vec::new();
        let query_type = QT_TO_ARGUMENT_CHARSET | QT_SHOW_SELECT_NUMBER;
        let mut p = Printer::new(r.items, r.thd, &mut text, query_type);
        r.lex.print(&mut p, unit);
        r.thd.push_warning_text(Severity::Note, ER_YES, text);
        Ok(())
    }
}

fn send(r: &mut Resolver, protocol: &mut Protocol, rows: &[ExplainRow]) -> Result<(), Reported> {
    use handler::{BINARY_FLAG, FieldType, NOT_NULL_FLAG, UNSIGNED_FLAG};
    let utf8 = my_charset_utf8mb4_0900_ai_ci;
    let column = |name, length, field_type, decimals, flags| SendField {
        db_name: b"",
        table_name: b"",
        org_table_name: b"",
        col_name: name,
        org_col_name: b"",
        length,
        flags,
        decimals,
        field_type,
    };
    let text = |name, length: u32| (column(name, length * 4, FieldType::VarString, 31, 0), utf8);
    let number = |name, length, decimals, field_type, flags| {
        (
            column(name, length, field_type, decimals, BINARY_FLAG | flags),
            my_charset_bin,
        )
    };
    let mut select_type = text(b"select_type", 19);
    select_type.0.flags = NOT_NULL_FLAG;
    let mut extra = text(b"Extra", 255);
    extra.0.flags = NOT_NULL_FLAG;
    // The result of a set operation has none.
    let id_flags = if rows.iter().all(|r| r.id.is_some()) {
        NOT_NULL_FLAG
    } else {
        0
    };
    let columns = [
        number(b"id", 4, 0, FieldType::Longlong, UNSIGNED_FLAG | id_flags),
        select_type,
        text(b"table", 64),
        (column(b"partitions", 6_316_032, FieldType::MediumBlob, 31, 0), utf8),
        text(b"type", 10),
        text(b"possible_keys", 64 * 64),
        text(b"key", 64),
        text(b"key_len", 64 * 64),
        text(b"ref", 64 * 16),
        number(b"rows", 11, 0, FieldType::Longlong, UNSIGNED_FLAG),
        number(b"filtered", 4, 2, FieldType::Double, 0),
        extra,
    ];
    protocol.send_result_metadata(r.thd, columns.into_iter(), SEND_NUM_ROWS | SEND_EOF)?;
    for row in rows {
        protocol.start_row();
        let string = |p: &mut Protocol, value: Option<&str>| match value {
            Some(value) => p.store_string(value.as_bytes(), utf8),
            None => p.store_null(),
        };
        let count = |p: &mut Protocol, value: Option<u64>| match value {
            Some(value) => p.store_longlong(value as i64, true, 0),
            None => p.store_null(),
        };
        count(protocol, row.id);
        string(protocol, Some(row.select_type));
        string(protocol, row.table.as_deref());
        protocol.store_null();
        string(protocol, row.join_type);
        for value in [&row.possible_keys, &row.key, &row.key_len, &row.reference] {
            string(protocol, value.as_deref());
        }
        count(protocol, row.rows);
        match row.filtered {
            Some(value) => protocol.store_double(value, 2, 0),
            None => protocol.store_null(),
        }
        string(protocol, row.extra.as_deref());
        protocol.end_row(r.thd)?;
    }
    r.thd.my_eof();
    Ok(())
}
