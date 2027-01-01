// Copyright (c) 2015, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, plugin/x/src/sql_statement_builder.cc, plugin/x/src/query_formatter.h.

//! The statement of `StmtExecute` with its arguments in place of the `?`.

use crate::getter_any::{ScalarValue, scalar_value};
use crate::messages::Any;
use crate::query_string_builder::{FormatValue, QueryStringBuilder};
use crate::xpl_error::Result;

pub const SQL_NAMESPACE: &[u8] = b"sql";

/// `std::ostream << double`, which is `%g`: six digits, and no zeros at the end.
pub fn ostream(value: f64) -> String {
    const PRECISION: i32 = 6;
    if !value.is_finite() {
        let text = if value.is_nan() { "nan" } else { "inf" };
        return if value.is_sign_negative() {
            format!("-{text}")
        } else {
            text.into()
        };
    }
    let trim = |digits: &str| match digits.contains('.') {
        true => digits.trim_end_matches('0').trim_end_matches('.').to_string(),
        false => digits.to_string(),
    };
    let scientific = format!("{value:.5e}");
    let (digits, exponent) = scientific.split_once('e').unwrap_or((&scientific, "0"));
    let exponent: i32 = exponent.parse().unwrap_or(0);
    if (-4..PRECISION).contains(&exponent) {
        let decimals = (PRECISION - 1 - exponent) as usize;
        return trim(&format!("{value:.decimals$}"));
    }
    let sign = if exponent < 0 { '-' } else { '+' };
    format!("{}e{sign}{:02}", trim(digits), exponent.abs())
}

/// `Sql_statement_builder::build`
pub fn build(qb: &mut QueryStringBuilder, query: &[u8], args: &[Any]) -> Result {
    qb.put(query);
    for arg in args {
        let text;
        let value = match scalar_value(arg)? {
            ScalarValue::String(value) | ScalarValue::Octets(value, _) => FormatValue::Text(value),
            plain => {
                text = match plain {
                    ScalarValue::Signed(n) => n.to_string(),
                    ScalarValue::Unsigned(n) => n.to_string(),
                    ScalarValue::Double(n) => ostream(n),
                    ScalarValue::Float(n) => ostream(n.into()),
                    ScalarValue::Bool(value) => value.to_string(),
                    _ => "NULL".into(),
                };
                FormatValue::Plain(text.as_bytes())
            }
        };
        qb.format(&value)?;
    }
    Ok(())
}

#[test]
fn numbers_as_a_cpp_stream_writes_them() {
    for (value, text) in [
        (0.0, "0"),
        (1.5, "1.5"),
        (-123456.0, "-123456"),
        (1234567.0, "1.23457e+06"),
        (0.0001, "0.0001"),
        (0.00001234, "1.234e-05"),
        (1e100, "1e+100"),
        (999999.5, "1e+06"),
        (f64::from(0.1f32), "0.1"),
    ] {
        assert_eq!(ostream(value), text);
    }
}
