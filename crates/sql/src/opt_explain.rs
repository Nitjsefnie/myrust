// Copyright (c) 2011, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/opt_explain.cc (explain_query), sql/opt_explain_traditional.cc (send_headers, flush_entry).

//! EXPLAIN SELECT: the traditional table with a note that has the query as it was understood, or the plan as a tree or JSON.
//! Not here: statements that change rows, FORMAT=JSON in its version 1.

use crate::sql_select::SqlCmdDml;
use errors::{ER_EXPLAIN_ANALYZE_JSON_FORMAT_VERSION_NOT_SUPPORTED, ER_NOT_SUPPORTED_YET, ER_YES};
use item::item_func_var::ItemFuncSetUserVar;
use item::{
    Derivation, EvalContext, Item, Printer, QT_SHOW_SELECT_NUMBER, QT_TO_ARGUMENT_CHARSET, QT_TO_SYSTEM_CHARSET,
};
use parser::ExplainFormatType;
use protocol::{Protocol, SEND_EOF, SEND_NUM_ROWS, SendField};
use query::{Executor, ExplainPaths, ExplainRow, QueryResultDo, Resolver, explain_traditional};
use session::{Reported, Severity};
use strings::{my_charset_bin, my_charset_utf8mb4_0900_ai_ci};

/// `Explain_format` and its options.
#[derive(Clone)]
pub struct Format {
    pub kind: ExplainFormatType,
    pub is_analyze: bool,
    /// `INTO @a`
    pub into: Option<Box<[u8]>>,
}

/// Runs the optimizer for the statement in it, but not the statement.
pub struct SqlCmdExplain {
    pub cmd: Box<dyn SqlCmdDml>,
    pub format: Format,
}

impl SqlCmdDml for SqlCmdExplain {
    fn is_data_change_stmt(&self) -> bool {
        false
    }

    fn prepare_inner(&mut self, r: &mut Resolver) -> Result<(), Reported> {
        r.lex.is_explain = true;
        self.cmd.prepare_inner(r)
    }

    fn execute_inner(&mut self, r: &mut Resolver, protocol: &mut Protocol) -> Result<(), Reported> {
        let unit = r.lex.unit.expect("a query was made");
        let json_version = r.thd.variables.explain_json_format_version;
        let iterator_based = match self.format.kind {
            ExplainFormatType::Traditional => false,
            ExplainFormatType::Tree => true,
            ExplainFormatType::Json => json_version == 2,
        };
        if self.format.is_analyze && !iterator_based {
            return Err(match self.format.kind {
                ExplainFormatType::Json => r
                    .thd
                    .my_error(ER_EXPLAIN_ANALYZE_JSON_FORMAT_VERSION_NOT_SUPPORTED, &[]),
                _ => {
                    let what = "EXPLAIN ANALYZE with TRADITIONAL format";
                    r.thd.my_error(ER_NOT_SUPPORTED_YET, &[what.into()])
                }
            });
        }
        r.lex.is_explain_analyze = self.format.is_analyze;
        r.optimize_expression(unit)?;
        if self.format.is_analyze {
            Executor::new(r.lex).execute(r.thd, r.items, r.tables, &mut QueryResultDo)?;
        }
        r.collect_const_values()?;
        if iterator_based {
            return self.explain_iterator(r, protocol);
        }
        if self.format.kind == ExplainFormatType::Json {
            let what = "EXPLAIN FORMAT=JSON with explain_json_format_version=1";
            return Err(r.thd.my_error(ER_NOT_SUPPORTED_YET, &[what.into()]));
        }
        let rows = explain_traditional(r.lex, r.items, r.tables);
        let text = query_text(r, QT_TO_ARGUMENT_CHARSET | QT_SHOW_SELECT_NUMBER);
        r.thd.push_warning_text(Severity::Note, ER_YES, text);
        send(r, protocol, &rows)
    }
}

/// `print_query_for_explain`
fn query_text(r: &Resolver, query_type: u32) -> Vec<u8> {
    let mut text = Vec::new();
    let unit = r.lex.unit.expect("a query was made");
    let mut p = Printer::new(r.items, r.thd, &mut text, query_type);
    r.lex.print(&mut p, unit);
    text
}

impl SqlCmdExplain {
    /// `ExplainIterator`
    fn explain_iterator(&self, r: &mut Resolver, protocol: &mut Protocol) -> Result<(), Reported> {
        let query = query_text(r, QT_TO_SYSTEM_CHARSET | QT_SHOW_SELECT_NUMBER);
        let mut paths = ExplainPaths {
            lex: r.lex,
            items: r.items,
            tables: r.tables,
            thd: r.thd,
        };
        let plan = paths.query_plan(None);
        let text = if self.format.kind == ExplainFormatType::Json {
            ExplainPaths::json(plan, query, "select")
        } else {
            let mut text = String::new();
            ExplainPaths::tree(&plan, 0, &mut text);
            text.into_bytes()
        };
        if let Some(name) = &self.format.into {
            let cs = my_charset_utf8mb4_0900_ai_ci;
            let value = Item::string(text, cs, Derivation::Implicit);
            let value = r.items.add(value);
            let services = Executor::new(r.lex);
            let cx = &mut EvalContext {
                thd: r.thd,
                items: r.items,
                tables: r.tables,
                services: &services,
            };
            ItemFuncSetUserVar::new(name).check(cx, &[value])?.update(cx.thd)?;
            r.thd.my_ok(1, 0, b"");
            return Ok(());
        }
        let utf8 = my_charset_utf8mb4_0900_ai_ci;
        let column = SendField {
            db_name: b"",
            table_name: b"",
            org_table_name: b"",
            col_name: b"EXPLAIN",
            org_col_name: b"",
            length: 78 * 4,
            flags: handler::NOT_NULL_FLAG,
            decimals: 31,
            field_type: handler::FieldType::VarString,
        };
        protocol.send_result_metadata(r.thd, [(column, utf8)].into_iter(), SEND_NUM_ROWS | SEND_EOF)?;
        protocol.start_row();
        protocol.store_string(&text, utf8);
        protocol.end_row(r.thd)?;
        r.thd.my_eof();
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
        string(protocol, row.partitions.as_deref());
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
