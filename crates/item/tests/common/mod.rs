// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
//! What the tests share.
#![allow(dead_code)]

use handler::{BINARY_FLAG, FieldType, NOT_NULL_FLAG, UNSIGNED_FLAG};
use item::*;
use protocol::{Net, Protocol, Vio, VioType};
use session::{Reported, Thd};
use std::io;
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub mod table;

/// The expressions of the tests have no names.
pub struct NoNames;

impl NameResolver for NoNames {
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
    let parsed = parser::parse(text.as_bytes(), &options);
    let parsed = parsed.unwrap_or_else(|e| panic!("{expression}: {:?}", e.message.code));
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

/// The value as the client gets it: as the only column of a row.
fn sent_value(cx: &mut EvalContext, id: ItemId) -> Result<String, Reported> {
    let listener = Listener::default();
    let net = Net::new(Some(Box::new(listener.clone())), cx.thd.shared.clone());
    let mut protocol = Protocol::new(net);
    cx.send_result_set_row(&mut protocol, &[id], &mut SqlString::default())?;
    protocol.flush(cx.thd)?;
    let packet = listener.0.lock().unwrap();
    // Behind the header of the packet stand the length of the text and the text.
    let (length, rest) = (packet[4], &packet[5..]);
    let text = match length {
        251 => return Ok("NULL".into()),
        252 => &rest[2..],
        253 => &rest[3..],
        254 => &rest[8..],
        _ => rest,
    };
    let text = String::from_utf8_lossy(text).replace('\0', " ");
    Ok(text.trim_matches(' ').to_owned())
}

/// Value, error, warnings, type, length, decimals and flags: a line of a file made by `tools/expression_cases.py` without the expression.
fn evaluate(thd: &mut Thd, expression: &str, tables: &mut OpenTables) -> [String; 7] {
    let mut items = Items::default();
    let made = parse(thd, &mut items, tables, expression);
    let mut cx = ResolveContext {
        thd,
        items: &mut items,
        tables,
        names: &mut NoNames,
        view_context_analysis: false,
    };
    let result = made.and_then(|mut id| {
        cx.fix_fields(&mut id)?;
        Ok((id, sent_value(&mut cx.eval(), id)?))
    });
    let da = thd.da();
    let of = |severity| {
        let conditions = da.conditions.iter().filter(|c| c.severity == severity);
        let texts = conditions.map(|c| format!("{} {}", c.mysql_errno, String::from_utf8_lossy(&c.message_text)));
        texts.collect::<Vec<_>>().join("|")
    };
    let (error, warnings) = (of(session::Severity::Error), of(session::Severity::Warning));
    da.reset_status();
    da.reset_conditions();
    let Ok((id, value)) = result else {
        return ["".into(), error, warnings, "".into(), "".into(), "".into(), "".into()];
    };
    let field = items.make_field(id);
    let type_name = match field.field_type {
        FieldType::Varchar => "VAR_STRING".into(),
        t => format!("{t:?}").to_uppercase(),
    };
    let mut flags = Vec::new();
    for (flag, name) in [
        (NOT_NULL_FLAG, "NOT_NULL"),
        (UNSIGNED_FLAG, "UNSIGNED"),
        (BINARY_FLAG, "BINARY"),
    ] {
        if field.flags & flag != 0 {
            flags.push(name);
        }
    }
    // `Protocol::send_field_metadata`: as long as it can be in the character set of the client.
    let cs = items.charset_for_protocol(id);
    let length = if cs == my_charset_bin {
        field.length
    } else {
        field.length / cs.mbmaxlen * 4
    };
    let (length, decimals) = (length.to_string(), field.decimals.to_string());
    [value, error, warnings, type_name, length, decimals, flags.join(" ")]
}

/// Evaluates every expression of the file and compares with what MySQL said.
pub fn check_file(cases: &str) {
    check_file_with(cases, &mut OpenTables::default(), |_, _, _| {});
}

/// The same for expressions of the columns of a table: `load` puts the row of that number, which stands behind the expression, in its place.
pub fn check_file_with(cases: &str, tables: &mut OpenTables, load: impl Fn(&mut Thd, &mut OpenTables, usize)) {
    let mut thd = Thd::new(1);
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
        let expression = match f[0].rsplit_once(" @").filter(|(_, row)| row.parse::<u32>().is_ok()) {
            Some((expression, row)) => {
                load(&mut thd, tables, row.parse().expect("the number of a row"));
                expression
            }
            None => f[0],
        };
        let got = evaluate(&mut thd, expression, tables);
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
    thd.user_time = 1_600_000_000_000_000;
    thd.set_time();
}
