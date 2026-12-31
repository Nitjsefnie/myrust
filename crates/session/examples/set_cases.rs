// Copyright (c) 2026, the myrust contributors.

//! The half of `tools/compare_set.py` that is ours: reads `SCOPE NAME LITERAL` lines, sets, and prints what MySQL's client
//! would show of `SHOW WARNINGS` and `SELECT 'v', @@SCOPE.NAME`.

use session::set_var::{SetValue, VarType, set_variable};
use session::system_variables::find_sys_var;
use session::{Severity, Thd, Value};
use std::io::{BufRead, Write};

fn value(literal: &str) -> SetValue {
    match literal {
        "DEFAULT" => SetValue::Default,
        "NULL" => SetValue::Null,
        "TRUE" => SetValue::Int(1),
        t if t.starts_with('\'') => {
            let inner = &t[1..t.len() - 1];
            SetValue::Str(inner.replace("\\'", "'").replace("\\\\", "\\").into_bytes())
        }
        t if t.contains('e') => SetValue::Real(t.parse().unwrap()),
        t => match (t.parse(), t.parse()) {
            (Ok(v), _) => SetValue::Int(v),
            (_, Ok(v)) => SetValue::Uint(v),
            _ => SetValue::Decimal(t.parse().unwrap()),
        },
    }
}

fn main() {
    let mode = std::env::args().nth(1).expect("the sql_mode");
    let mut thd = Thd::new(1);
    let mut out = std::io::stdout().lock();
    for line in std::io::stdin().lock().lines().map(Result::unwrap) {
        let [scope, name, literal] = line.split('\t').collect::<Vec<_>>()[..] else {
            panic!("{line}")
        };
        let _ = set_variable(
            &mut thd,
            VarType::Session,
            b"sql_mode",
            SetValue::Str(mode.clone().into()),
        );
        thd.da().reset_status();
        thd.da().reset_conditions();
        let (var_type, global) = match scope {
            "GLOBAL" => (VarType::Global, true),
            _ => (VarType::Session, false),
        };
        let before = shown(&mut thd, name, global);
        let _ = set_variable(&mut thd, var_type, name.as_bytes(), value(literal));
        writeln!(out, "#").unwrap();
        for c in &thd.da().conditions {
            let level = match c.severity {
                Severity::Note => "Note",
                Severity::Warning => "Warning",
                Severity::Error => "Error",
            };
            let text = String::from_utf8_lossy(&c.message_text).into_owned();
            writeln!(out, "{level}\t{}\t{text}", c.mysql_errno).unwrap();
        }
        let now = shown(&mut thd, name, global);
        // Each case begins with the default, whatever the one before has done.
        thd.da().reset_status();
        let _ = set_variable(&mut thd, var_type, name.as_bytes(), SetValue::Default);
        thd.da().reset_status();
        match now {
            None => {}
            now if now == before => writeln!(out, "v\t(unchanged)").unwrap(),
            Some(now) => writeln!(out, "v\t{now}").unwrap(),
        }
    }
}

/// The value as the client shows it; `None` where the variable has none in this scope.
fn shown(thd: &mut Thd, name: &str, global: bool) -> Option<String> {
    let var = find_sys_var(name.as_bytes())?;
    let raw = match global {
        true if !var.is_session_only() => var.global_value(thd),
        false if !var.is_global() => var.session_value(thd),
        _ => return None,
    };
    let text = match var.to_sql(raw.clone()) {
        Value::Null => b"NULL".to_vec(),
        Value::Bool(v) => vec![b'0' + u8::from(v)],
        _ => var.to_text(raw),
    };
    Some(String::from_utf8_lossy(&text).into_owned())
}
