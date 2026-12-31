// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
//! `+`, `-` and `*` on literals of every type, against the answers of MySQL 9.7.4 (made by `tools/arithmetic_cases.py`).

use handler::FieldType;
use item::item_func::{ItemFuncMinus, ItemFuncMul, ItemFuncPlus};
use item::*;
use session::{Reported, Thd};

struct NoNames;
impl NameResolver for NoNames {
    fn resolve_field(&mut self, _: &mut Thd, _: &mut Items, _: &OpenTables, _: ItemId) -> Result<(), Reported> {
        unreachable!()
    }
    fn resolve_subquery(&mut self, _: &mut Thd, _: &mut Items, _: &OpenTables, _: ItemId) -> Result<(), Reported> {
        unreachable!()
    }
}

/// The literal as the grammar makes it.
fn literal(text: &str) -> Item {
    let quoted = |s: &str| s.trim_matches('\'').as_bytes().to_vec();
    if text == "NULL" {
        Item::null()
    } else if text == "TRUE" {
        Item::bool(true)
    } else if let Some(digits) = text.strip_prefix("0x") {
        Item::hex(digits.as_bytes())
    } else if let Some(digits) = text.strip_prefix('b') {
        Item::bin(&quoted(digits))
    } else if text.starts_with('\'') {
        Item::string(
            quoted(text),
            strings::my_charset_utf8mb4_0900_ai_ci,
            Derivation::Coercible,
        )
    } else if text.contains('e') {
        Item::float_literal(text.as_bytes()).unwrap()
    } else if text.contains('.') || text.len() > 20 {
        Item::decimal_literal(text.as_bytes())
    } else {
        Item::int_literal(text.as_bytes(), text.parse::<i64>().is_err())
    }
}

/// Value, error, warnings, type, length, decimals, and whether it is unsigned: a line of the file without the operands.
fn evaluate(thd: &mut Thd, a: &str, op: &str, b: &str) -> [String; 7] {
    let imp: Box<dyn FuncImpl> = match op {
        "+" => Box::new(ItemFuncPlus),
        "-" => Box::new(ItemFuncMinus),
        _ => Box::new(ItemFuncMul),
    };
    let mut items = Items::default();
    let args = [items.add(literal(a)), items.add(literal(b))];
    let mut id = items.add(Item::func(imp, args));
    let mut tables = OpenTables::default();
    let mut names = NoNames;
    let mut cx = ResolveContext {
        thd,
        items: &mut items,
        tables: &mut tables,
        names: &mut names,
        view_context_analysis: false,
    };
    let mut value = SqlString::default();
    let result = cx.fix_fields(&mut id).and_then(|()| cx.eval().val_str(id, &mut value));
    let base = items[id].base.clone();
    let da = thd.da();
    let of = |severity| {
        let conditions = da.conditions.iter().filter(|c| c.severity == severity);
        let texts = conditions.map(|c| format!("{} {}", c.mysql_errno, String::from_utf8_lossy(&c.message_text)));
        texts.collect::<Vec<_>>().join("|")
    };
    let (error, warnings) = (of(session::Severity::Error), of(session::Severity::Warning));
    da.reset_status();
    da.reset_conditions();
    let Ok(some) = result else {
        return ["".into(), error, warnings, "".into(), "".into(), "".into(), "".into()];
    };
    let type_name = match base.data_type {
        FieldType::Longlong => "LONGLONG",
        FieldType::Newdecimal => "NEWDECIMAL",
        FieldType::Double => "DOUBLE",
        _ => "?",
    };
    let value = some.map_or("NULL".into(), |()| {
        String::from_utf8_lossy(value.as_bytes()).into_owned()
    });
    let unsigned = if base.unsigned_flag { "UNSIGNED" } else { "" };
    let (length, decimals) = (base.max_length.to_string(), base.decimals.to_string());
    [
        value,
        error,
        warnings,
        type_name.into(),
        length,
        decimals,
        unsigned.into(),
    ]
}

#[test]
fn arithmetic_is_mysqls() {
    let mut thd = Thd::new(1);
    let mut wrong = Vec::new();
    let cases = include_str!("arithmetic.tsv");
    for line in cases.lines() {
        let mut f: Vec<&str> = line.split('\t').collect();
        f.resize(10, "");
        let flags = if f[9].contains("UNSIGNED") { "UNSIGNED" } else { "" };
        let expected = [f[3], f[4], f[5], f[6], f[7], f[8], flags];
        let got = evaluate(&mut thd, f[0], f[1], f[2]);
        if got != expected {
            wrong.push(format!(
                "{} {} {}\n  MySQL {expected:?}\n  ours  {got:?}",
                f[0], f[1], f[2]
            ));
        }
    }
    let (count, first) = (
        wrong.len(),
        wrong.iter().take(12).cloned().collect::<Vec<_>>().join("\n"),
    );
    assert!(
        wrong.is_empty(),
        "{count} of {} differ:\n{first}",
        cases.lines().count()
    );
}
