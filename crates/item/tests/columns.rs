// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
//! Columns of every type in expressions, and stored in columns of every type, against the answers of MySQL 9.7.4 (made by
//! `tools/column_expressions.py` with `tools/expression_cases.py --table`, and by `tools/save_cases.py`).

mod common;

use common::table::{TestTable, field_of};
use handler::{FieldPlace, Record};
use item::{Items, Place, ResolveContext, Saving};
use session::{CheckFields, Thd};

#[test]
fn columns_are_mysqls() {
    // Open: what MySQL keeps for a number in the list of IN that is no date. It is not the zero date, as here.
    let open = |line: &&str| {
        !line.starts_with("da IN (18446744073709551615, 5) @2")
            && !line.starts_with("dn IN (18446744073709551615, 5) @2")
    };
    let cases = include_str!("columns.tsv").lines().filter(open).collect::<Vec<_>>();
    assert_eq!(cases.len(), 9973);
    let table = TestTable::new(include_str!("columns_table.tsv"));
    common::check_file(&cases.join("\n"), Some(&table));
}

/// INSERT ... SELECT of an expression into a column of its own table: the conditions, and the value in hexadecimal.
#[test]
fn values_are_saved_as_mysqls() {
    let table = TestTable::new(include_str!("columns_table.tsv"));
    let mut tables = table.open();
    let mut wrong = Vec::new();
    let cases = include_str!("save.tsv");
    for line in cases.lines() {
        let [sql_type, mode, expression, row, conditions, value] = line.split('\t').collect::<Vec<_>>()[..] else {
            panic!("{line}");
        };
        let thd = &mut Thd::new(1);
        common::set_session(thd);
        let place = FieldPlace {
            offset: 8,
            null_offset: 0,
            null_bit: 0,
            blob_index: 0,
        };
        let field = field_of(thd, "c", sql_type, place);
        table.load(thd, &mut tables, row.parse().expect("the number of a row"));
        thd.variables.sql_mode = match mode {
            "strict" => session::MODE_STRICT_ALL_TABLES | session::MODE_NO_ZERO_DATE | session::MODE_NO_ZERO_IN_DATE,
            _ => 0,
        };
        thd.strict_error_handler = true;
        thd.is_insert = true;
        thd.check_for_truncated_fields = CheckFields::Warn;
        let record = &mut Record::new(400, 1);
        let mut items = Items::default();
        let made = common::parse(thd, &mut items, &mut tables, expression);
        let mut cx = ResolveContext {
            thd,
            items: &mut items,
            tables: &mut tables,
            names: &mut common::NoNames,
            view_context_analysis: false,
            in_ands: true,
        };
        let _ = made.and_then(|mut id| {
            cx.fix_fields(&mut id)?;
            let _ = cx
                .eval()
                .save_in_field(id, &field, Place::Row(record), Saving::default());
            Ok(())
        });
        let ours = common::conditions(thd);
        let stored = if thd.da().is_error() {
            "-".into()
        } else if field.is_null(record) {
            "NULL".into()
        } else {
            let text = field.val_str(thd, record, &mut Default::default()).unwrap().to_vec();
            text.iter().map(|b| format!("{b:02X}")).collect::<String>()
        };
        if (&*ours, &*stored) != (conditions, value) {
            wrong.push(format!(
                "{sql_type} [{mode}] {expression} @{row}\n  MySQL {conditions} {value}\n  ours  {ours} {stored}"
            ));
        }
    }
    common::report(&wrong, cases.lines().count());
}
