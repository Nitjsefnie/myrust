// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
//! What the tests share.
#![allow(dead_code)]

use handler::{BINARY_FLAG, FieldType, NOT_NULL_FLAG, UNSIGNED_FLAG};
use item::*;
use protocol::mysql_com::{CLIENT_DEPRECATE_EOF, CLIENT_PROTOCOL_41};
use protocol::{Net, Protocol, SEND_NUM_ROWS, Vio, VioType};
use session::{Reported, Thd};
use std::io;
use std::ops::Range;
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub mod table;
use table::TestTable;

/// The expressions of the tests have no names.
pub struct NoNames;

impl NameResolver for NoNames {
    fn check_grouping(&self, _: &mut Thd, _: usize) -> Result<TableMap, Reported> {
        unreachable!("no query is around it")
    }
    /// A column of the only table.
    fn resolve_field(
        &mut self,
        _: &mut Thd,
        items: &mut Items,
        tables: &mut OpenTables,
        item: &mut ItemId,
    ) -> Result<(), Reported> {
        let table = &tables[TableId(0)];
        let ItemKind::Field(ItemField { ident, .. }) = &items[*item].kind else {
            unreachable!("only columns have names");
        };
        let name = &*ident.field_name;
        let found = table.share.fields.iter().position(|f| f.field_name.as_bytes() == name);
        let index = found.expect("the column is in the table");
        items.set_field(*item, TableId(0), table, index as u16);
        items[*item].base.used_tables = 1;
        if let ItemKind::Field(f) = &mut items[*item].kind {
            f.ident.db_name = Some(table.share.db.as_bytes().into());
            f.ident.table_name = Some(table.share.table_name.as_bytes().into());
        }
        Ok(())
    }
    fn resolve_ref(&mut self, _: &mut Thd, _: &mut Items, _: &mut OpenTables, _: &mut ItemId) -> Result<(), Reported> {
        unreachable!()
    }
    fn resolve_subquery(
        &mut self,
        _: &mut Thd,
        _: &mut Items,
        _: &mut OpenTables,
        _: &mut ItemId,
    ) -> Result<(), Reported> {
        unreachable!()
    }
    fn init_sum_func_check(&mut self, _: &mut Thd, _: &mut Items, _: ItemId) -> Result<(), Reported> {
        Ok(())
    }
    fn check_sum_func(&mut self, _: &mut Thd, _: &mut Items, _: &mut ItemId) -> Result<(), Reported> {
        Ok(())
    }
}

/// The items of an expression, as the parser and `itemize` of crate `query` make them; not resolved.
pub fn parse(thd: &mut Thd, items: &mut Items, tables: &mut OpenTables, expression: &str) -> Result<ItemId, Reported> {
    let text = format!("SELECT {expression} AS v");
    thd.set_query(Some(text.as_bytes().into()));
    let options = parser::ParserOptions {
        sql_mode: thd.variables.sql_mode,
        ..Default::default()
    };
    let (parsed, _) = query::parse_sql(thd, text.as_bytes(), &options)?;
    let parser::Statement::Select(select) = parsed.statement else {
        panic!("{expression} is no expression");
    };
    let mut lex = query::Lex {
        text: text.as_bytes().into(),
        yacc_lock_type: handler::ThrLockType::ReadDefault,
        ..Default::default()
    };
    let mut resolver = query::Resolver {
        thd,
        items,
        tables,
        lex: &mut lex,
    };
    resolver.new_top_level_query()?;
    resolver.contextualize_select(*select)?;
    let block = lex[lex.unit.expect("the query stands")].query_blocks[0];
    Ok(lex[block].fields[0])
}

/// The client of the tests: it only listens.
#[derive(Clone, Default)]
struct Listener(Arc<Mutex<Vec<u8>>>);

impl Vio for Listener {
    fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
        Ok(0)
    }
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn set_read_timeout(&mut self, _: Option<Duration>) {}
    fn set_write_timeout(&mut self, _: Option<Duration>) {}
    fn vio_type(&self) -> VioType {
        VioType::Socket
    }
    fn shutdown_fn(&self) -> Arc<dyn Fn() + Send + Sync> {
        Arc::new(|| {})
    }
}

/// Value, type, length, decimals and flags as the client gets them: a result of one column and one row.
fn sent(cx: &mut EvalContext, id: ItemId) -> Result<[String; 5], Reported> {
    let listener = Listener::default();
    let net = Net::new(Some(Box::new(listener.clone())), cx.thd.shared.clone());
    let mut protocol = Protocol::new(net);
    protocol.set_client_capabilities(CLIENT_PROTOCOL_41 | CLIENT_DEPRECATE_EOF);
    cx.items
        .send_result_metadata(cx.thd, &mut protocol, &[id], SEND_NUM_ROWS)?;
    cx.send_result_set_row(&mut protocol, &[id], &mut SqlString::default())?;
    protocol.flush(cx.thd)?;
    let bytes = listener.0.lock().unwrap();
    let mut packets = Vec::new();
    let mut rest = &bytes[..];
    while let [a, b, c, _, tail @ ..] = rest {
        let (packet, tail) = tail.split_at(u32::from_le_bytes([*a, *b, *c, 0]) as usize);
        packets.push(packet);
        rest = tail;
    }
    let [_, column, row] = packets[..] else {
        panic!("{} packets", packets.len());
    };
    // Behind the names, each with its length before it, and a 12: character set, length, type, flags, decimals.
    let names = (0..6).fold(0, |at, _| at + 1 + column[at] as usize);
    let [_, _, _, l0, l1, l2, l3, field_type, f0, f1, decimals, ..] = column[names..] else {
        panic!("a short description");
    };
    let length = u32::from_le_bytes([l0, l1, l2, l3]).to_string();
    let type_name = format!("{:?}", FieldType::from_number(field_type).expect("a type")).to_uppercase();
    let type_name = ["VARSTRING", "TINYBLOB", "MEDIUMBLOB", "LONGBLOB"]
        .iter()
        .zip(["VAR_STRING", "TINY_BLOB", "MEDIUM_BLOB", "LONG_BLOB"])
        .find(|(name, _)| **name == type_name)
        .map_or(type_name.clone(), |(_, name)| name.to_owned());
    let bits = u32::from(u16::from_le_bytes([f0, f1]));
    let flags = [
        (NOT_NULL_FLAG, "NOT_NULL"),
        (UNSIGNED_FLAG, "UNSIGNED"),
        (BINARY_FLAG, "BINARY"),
    ];
    let flags = flags.iter().filter(|(flag, _)| bits & flag != 0).map(|(_, name)| *name);
    let flags = flags.collect::<Vec<_>>().join(" ");
    let text = match row[0] {
        251 => b"NULL",
        252 => &row[3..],
        253 => &row[4..],
        254 => &row[9..],
        _ => &row[1..],
    };
    let text = String::from_utf8_lossy(text).replace('\0', " ");
    let text = text.trim_matches(' ').to_owned();
    Ok([text, type_name, length, decimals.to_string(), flags])
}

/// Value, error, warnings, type, length, decimals and flags: a line of a file made by `tools/expression_cases.py` without the expression.
fn evaluate(
    thd: &mut Thd,
    expression: &str,
    tables: &mut OpenTables,
    rows: Option<(&TestTable, Range<usize>)>,
) -> [String; 7] {
    let mut items = Items::default();
    let made = parse(thd, &mut items, tables, expression);
    let mut cx = ResolveContext {
        thd,
        items: &mut items,
        tables,
        names: &mut NoNames,
        view_context_analysis: false,
        in_ands: true,
    };
    let result = made.and_then(|mut id| {
        cx.fix_fields(&mut id)?;
        if rows.is_some() {
            cx.cast_incompatible_args(id)?;
        }
        let mut aggregates = Vec::new();
        cx.items.aggregates(id, &mut aggregates);
        let mut cx = cx.eval();
        for &sum in &aggregates {
            let ItemKind::Sum(sum) = &cx.items[sum].kind else {
                unreachable!("only aggregates were asked for");
            };
            sum.imp.clear();
        }
        if let Some((table, rows)) = rows {
            for row in rows {
                table.load(cx.thd, cx.tables, row);
                for &sum in &aggregates {
                    cx.add_row(sum)?;
                }
            }
        }
        sent(&mut cx, id)
    });
    let da = thd.da();
    let of = |severity| {
        let conditions = da.conditions.iter().filter(|c| c.severity == severity);
        // As the client gets them: from the character set of messages to its own.
        let sent = |text: &[u8]| {
            let mut out = SqlString::default();
            out.copy_converted(
                text,
                strings::my_charset_utf8mb3_general_ci,
                strings::my_charset_utf8mb4_bin,
            );
            String::from_utf8_lossy(out.as_bytes()).into_owned()
        };
        let texts = conditions.map(|c| format!("{} {}", c.mysql_errno, sent(&c.message_text)));
        texts.collect::<Vec<_>>().join("|")
    };
    let (error, warnings) = (of(session::Severity::Error), of(session::Severity::Warning));
    da.reset_status();
    da.reset_conditions();
    let [value, type_name, length, decimals, flags] = result.unwrap_or_default();
    [value, error, warnings, type_name, length, decimals, flags]
}

/// Evaluates every expression of the file and compares with what MySQL said. `table`: of its rows those are read that stand behind the
/// expression, one (`@2`) or a group (`@1-3`).
pub fn check_file(cases: &str, table: Option<&TestTable>) {
    let mut thd = Thd::new(1);
    let mut tables = table.map(TestTable::open).unwrap_or_default();
    set_session(&mut thd);
    let mut wrong = Vec::new();
    for line in cases.lines() {
        let mut f: Vec<&str> = line.split('\t').collect();
        f.resize(8, "");
        // The client adds NUM by the type, and prints nothing for no flag at all.
        let flags = f[7]
            .split(' ')
            .filter(|w| ["NOT_NULL", "UNSIGNED", "BINARY"].contains(w));
        let flags = flags.collect::<Vec<_>>().join(" ");
        let expected = [f[1], f[2], f[3], f[4], f[5], f[6], &flags];
        let (mut expression, mut rows) = (f[0], None);
        if let (Some(table), Some((text, label))) = (table, f[0].rsplit_once(" @")) {
            let (first, last) = label.split_once('-').unwrap_or((label, label));
            let number = |text: &str| text.parse::<usize>().expect("the number of a row");
            (expression, rows) = (text, Some((table, number(first)..number(last) + 1)));
        }
        let got = evaluate(&mut thd, expression, &mut tables, rows);
        if got != expected {
            wrong.push(format!("{}\n  MySQL {expected:?}\n  ours  {got:?}", f[0]));
        }
    }
    report(&wrong, cases.lines().count());
}

/// Fails with the first differences.
pub fn report(wrong: &[String], count: usize) {
    let shown = std::env::var("SHOW").map_or(25, |n| n.parse().expect("a number"));
    let first = wrong.iter().take(shown).cloned().collect::<Vec<_>>().join("\n");
    assert!(wrong.is_empty(), "{} of {count} differ:\n{first}", wrong.len());
}

/// The conditions as SHOW WARNINGS and the client write them.
pub fn conditions(thd: &mut Thd) -> String {
    let conditions = thd.da().conditions.iter().map(|c| {
        let text = String::from_utf8_lossy(&c.message_text).replace('\\', "\\\\");
        format!("{:?} {} {text}", c.severity, c.mysql_errno)
    });
    conditions.collect::<Vec<_>>().join(" | ")
}

/// Time zone and time as the tools set them.
pub fn set_session(thd: &mut Thd) {
    thd.variables.time_zone = Some(b"+00:00"[..].into());
    thd.security_ctx.user = b"root".to_vec();
    thd.security_ctx.host = b"localhost".to_vec();
    thd.security_ctx.priv_user = b"root".to_vec();
    thd.security_ctx.priv_host = b"localhost".to_vec();
    thd.user_time = 1_600_000_000_000_000;
    thd.set_time();
    thd.da().reset_conditions();
}
