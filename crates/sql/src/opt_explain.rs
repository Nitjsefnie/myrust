// Copyright (c) 2011, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/opt_explain.cc (explain_query), sql/opt_explain_traditional.cc (send_headers, flush_entry).

//! EXPLAIN SELECT: the traditional table with a note that has the query as it was understood, or the plan as a tree or JSON.
//! or the plan of a statement that changes rows.

use crate::sql_select::SqlCmdDml;
use errors::{
    ER_EXPLAIN_ANALYZE_JSON_FORMAT_VERSION_NOT_SUPPORTED, ER_EXPLAIN_NOT_SUPPORTED, ER_NO_SUCH_THREAD,
    ER_NOT_SUPPORTED_YET, ER_YES,
};
use item::item_func_var::ItemFuncSetUserVar;
use item::{
    Derivation, EvalContext, Item, Printer, QT_NO_DATA_EXPANSION, QT_SHOW_SELECT_NUMBER, QT_TO_ARGUMENT_CHARSET,
    QT_TO_SYSTEM_CHARSET,
};
use parser::ExplainFormatType;
use protocol::{Protocol, SEND_EOF, SEND_NUM_ROWS, SendField};
use query::{
    Executor, ExplainPaths, Explained, ModType, ModificationPlan, QepRow, QueryResultDo, Resolver, RowsChange,
    raw_bytes,
};
use session::thd_manager::THD_MANAGER;
use session::{Reported, Severity, Sqlcom, Thd};
use std::sync::atomic::Ordering::Relaxed;
use strings::{
    SqlString, my_charset_bin, my_charset_utf8mb3_general_ci as system_charset_info, my_charset_utf8mb4_0900_ai_ci,
};

/// `Explain_format` and its options.
#[derive(Clone)]
pub struct Format {
    pub kind: ExplainFormatType,
    pub is_analyze: bool,
    /// `INTO @a`
    pub into: Option<Box<[u8]>>,
}

impl Format {
    fn is_iterator_based(&self, thd: &Thd) -> bool {
        match self.kind {
            ExplainFormatType::Traditional => false,
            ExplainFormatType::Tree => true,
            ExplainFormatType::Json => thd.variables.explain_json_format_version == 2,
        }
    }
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
        r.lex.explains_iterators = self.format.is_iterator_based(r.thd);
        r.check_secondary_engine()?;
        self.cmd.prepare_inner(r)?;
        match r.lex.only_in_secondary_engine {
            Some(_) => Err(r.no_secondary_engine()),
            None => Ok(()),
        }
    }

    fn execute_inner(&mut self, r: &mut Resolver, protocol: &mut Protocol) -> Result<(), Reported> {
        let iterator_based = self.format.is_iterator_based(r.thd);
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
        let plan = self.cmd.plan(r)?;
        if self.format.is_analyze {
            let is_changed = matches!(
                r.lex.sql_command,
                Sqlcom::Update | Sqlcom::UpdateMulti | Sqlcom::Delete | Sqlcom::DeleteMulti
            );
            if plan.is_none() && is_changed {
                return Err(r
                    .thd
                    .my_error(ER_NOT_SUPPORTED_YET, &["EXPLAIN ANALYZE on this query".into()]));
            }
            if plan.is_none() {
                Executor::new(r.lex).execute(r.thd, r.items, r.tables, &mut QueryResultDo)?;
            }
        }
        r.collect_const_values()?;
        if iterator_based {
            return self.explain_iterator(r, protocol, plan.as_ref());
        }
        let json = self.format.kind == ExplainFormatType::Json;
        let explained = match &plan {
            Some(plan) => r.explain_modification(plan, json),
            None => r.explain_query(json),
        };
        if self.format.into.is_none() {
            let text = query_text(r, QT_TO_ARGUMENT_CHARSET | QT_SHOW_SELECT_NUMBER);
            r.thd.push_warning_text(Severity::Note, ER_YES, text);
        }
        match explained {
            Explained::Rows(rows) => send(r, protocol, &rows),
            Explained::Json(text) => self.send_text(r, protocol, text),
        }
    }
}

/// `Sql_cmd_explain_other_thread::execute`. A session that waits for a statement has nothing to explain.
/// Not here: the plan of a statement that runs, which its own thread would have to tell.
pub fn explain_other(thd: &mut Thd, thread_id: u32) -> Result<(), Reported> {
    let Some(other) = THD_MANAGER.find_thd(thread_id) else {
        return Err(thd.my_error(ER_NO_SUCH_THREAD, &[(i64::from(thread_id)).into()]));
    };
    if thread_id == thd.shared.thread_id {
        return Err(thd.my_error(ER_EXPLAIN_NOT_SUPPORTED, &[]));
    }
    if other.server_idle.load(Relaxed) {
        thd.my_ok(0, 0, b"");
        return Ok(());
    }
    Err(thd.my_error(
        ER_NOT_SUPPORTED_YET,
        &["EXPLAIN FOR CONNECTION of a running statement".into()],
    ))
}

/// `print_query_for_explain`
fn query_text(r: &Resolver, query_type: u32) -> Vec<u8> {
    let mut text = Vec::new();
    let unit = r.lex.unit.expect("a query was made");
    let expansion = match r.lex.sql_command {
        Sqlcom::Select => 0,
        _ => QT_NO_DATA_EXPANSION,
    };
    let query_type = query_type | expansion;
    let mut p = Printer::new(r.items, r.thd, &mut text, query_type);
    r.lex.print(&mut p, unit);
    text
}

impl SqlCmdExplain {
    /// `ExplainIterator`
    fn explain_iterator(
        &self,
        r: &mut Resolver,
        protocol: &mut Protocol,
        plan: Option<&ModificationPlan>,
    ) -> Result<(), Reported> {
        let is_insert = matches!(plan, Some(p) if matches!(p.mod_type, ModType::Insert | ModType::Replace));
        let query = match plan {
            Some(_) if !is_insert => Vec::new(),
            _ => query_text(r, QT_TO_SYSTEM_CHARSET | QT_SHOW_SELECT_NUMBER),
        };
        let json = self.format.kind == ExplainFormatType::Json;
        let (query_type, changed) = match r.lex.sql_command {
            Sqlcom::Insert | Sqlcom::InsertSelect | Sqlcom::Replace | Sqlcom::ReplaceSelect => {
                let word = if r.lex.replaces { "Replace" } else { "Insert" };
                let change = r.lex.insert_table_leaf.map(|t| RowsChange::Insert(t, word));
                (if r.lex.replaces { "replace" } else { "insert" }, change)
            }
            Sqlcom::Update | Sqlcom::UpdateMulti => ("update", self.cmd.changed_tables(r).map(RowsChange::Update)),
            Sqlcom::Delete | Sqlcom::DeleteMulti => ("delete", self.cmd.changed_tables(r).map(RowsChange::Delete)),
            _ => ("select", None),
        };
        let mut paths = ExplainPaths {
            lex: r.lex,
            items: r.items,
            tables: r.tables,
            thd: r.thd,
        };
        let plan = match plan {
            Some(_) if !is_insert => ExplainPaths::not_executable(),
            _ => paths.query_plan(changed.as_ref()),
        };
        let text = if json {
            ExplainPaths::json(plan, query, query_type)
        } else {
            let mut text = String::new();
            ExplainPaths::tree(&plan, 0, &mut text);
            text.into_bytes()
        };
        self.send_text(r, protocol, text)
    }

    /// Sends the plan as one value, or puts it into the variable.
    fn send_text(&self, r: &mut Resolver, protocol: &mut Protocol, text: Vec<u8>) -> Result<(), Reported> {
        let utf8 = system_charset_info;
        let services = Executor::new(r.lex);
        let cx = &mut EvalContext {
            thd: r.thd,
            items: r.items,
            tables: r.tables,
            services: &services,
        };
        let mut plan = SqlString::from_bytes(&raw_bytes(&text), utf8);
        let _ = cx.check_well_formed_result(&mut plan, false, false);
        if let Some(name) = &self.format.into {
            let cs = my_charset_utf8mb4_0900_ai_ci;
            let value = Item::string(plan.as_bytes().to_vec(), cs, Derivation::Implicit);
            let value = r.items.add(value);
            let cx = &mut EvalContext {
                thd: r.thd,
                items: r.items,
                tables: r.tables,
                services: &services,
            };
            ItemFuncSetUserVar::new(name).check(cx, &[value])?.update(cx.thd)?;
            r.thd.my_ok(0, 0, b"");
            return Ok(());
        }
        let column = SendField {
            db_name: b"",
            table_name: b"",
            org_table_name: b"",
            col_name: b"EXPLAIN",
            org_col_name: b"",
            length: 78 * 3,
            flags: handler::NOT_NULL_FLAG,
            decimals: 31,
            field_type: handler::FieldType::VarString,
        };
        protocol.send_result_metadata(r.thd, [(column, utf8)].into_iter(), SEND_NUM_ROWS | SEND_EOF)?;
        protocol.start_row();
        protocol.store_string(plan.as_bytes(), utf8);
        protocol.end_row(r.thd)?;
        r.thd.my_eof();
        Ok(())
    }
}

fn send(r: &mut Resolver, protocol: &mut Protocol, rows: &[QepRow]) -> Result<(), Reported> {
    use handler::{BINARY_FLAG, FieldType, NOT_NULL_FLAG, UNSIGNED_FLAG};
    let utf8 = system_charset_info;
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
        count(protocol, row.id.map(u64::from));
        string(protocol, Some(&row.select_type_text()));
        string(protocol, row.table_name.as_deref());
        let list = |list: &[String]| (!list.is_empty()).then(|| list.join(","));
        string(protocol, list(&row.partitions).as_deref());
        string(protocol, row.join_type);
        let (possible_keys, reference) = (list(&row.possible_keys), list(&row.reference));
        for value in [&possible_keys, &row.key, &row.key_len, &reference] {
            string(protocol, value.as_deref().filter(|v| !v.is_empty()));
        }
        count(protocol, row.rows);
        match row.filtered {
            Some(value) => protocol.store_double(value.into(), 2, 0),
            None => protocol.store_null(),
        }
        string(protocol, row.extra_text().as_deref());
        protocol.end_row(r.thd)?;
    }
    r.thd.my_eof();
    Ok(())
}
