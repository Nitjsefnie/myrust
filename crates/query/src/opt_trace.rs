// Copyright (c) 2011, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/opt_trace.cc.

//! The text form of the optimizer trace, which EXPLAIN FORMAT=JSON has, too: JSON as it is written, an entry on each line.

/// `Opt_trace_stmt`: the objects and arrays that are open, and the text so far.
#[derive(Debug, Default)]
pub struct OptTrace {
    pub text: Vec<u8>,
    /// Of each open structure: its key, and whether it has an entry yet.
    pub open: Vec<(Option<&'static str>, bool)>,
    /// Of each of them, whether it is an array, whose entries have no key (`check_key`).
    pub is_array: Vec<bool>,
    pub end_markers: bool,
    pub one_line: bool,
}

/// `Opt_trace_stmt::append_escaped`
fn escape(value: &[u8], out: &mut Vec<u8>) {
    for &c in value {
        match c {
            b'\\' | b'"' => out.extend([b'\\', c]),
            b'\n' => out.extend(b"\\n"),
            b'\r' => out.extend(b"\\r"),
            b'\t' => out.extend(b"\\t"),
            0..32 => out.extend(format!("\\u{c:04x}").bytes()),
            _ => out.push(c),
        }
    }
}

impl OptTrace {
    fn next_line(&mut self) {
        if !self.one_line {
            self.text.push(b'\n');
            self.text.resize(self.text.len() + 2 * self.open.len(), b' ');
        }
    }

    fn entry(&mut self, key: Option<&'static str>) {
        if let Some((_, has_entries)) = self.open.last_mut() {
            if std::mem::replace(has_entries, true) {
                self.text.push(b',');
            }
            self.next_line();
        }
        if let Some(key) = key.filter(|_| self.is_array.last() != Some(&true)) {
            self.text.extend(format!("\"{key}\": ").bytes());
        }
    }

    fn open(&mut self, key: Option<&'static str>, bracket: u8) {
        self.entry(key);
        self.text.push(bracket);
        self.open.push((key, false));
        self.is_array.push(bracket == b'[');
    }

    fn close(&mut self, bracket: u8) {
        let (key, _) = self.open.pop().expect("a structure is open");
        self.is_array.pop();
        self.next_line();
        self.text.push(bracket);
        if let Some(key) = key.filter(|_| self.end_markers) {
            self.text.extend(format!(" /* {key} */").bytes());
        }
    }

    /// `Opt_trace_object` with what `f` puts into it.
    pub fn object<T>(&mut self, key: Option<&'static str>, f: impl FnOnce(&mut OptTrace) -> T) -> T {
        self.open(key, b'{');
        let result = f(self);
        self.close(b'}');
        result
    }

    /// `Opt_trace_array`
    pub fn array<T>(&mut self, key: Option<&'static str>, f: impl FnOnce(&mut OptTrace) -> T) -> T {
        self.open(key, b'[');
        let result = f(self);
        self.close(b']');
        result
    }

    /// `add_utf8`
    pub fn add_text(&mut self, key: Option<&'static str>, value: impl AsRef<[u8]>) {
        self.entry(key);
        self.text.push(b'"');
        escape(value.as_ref(), &mut self.text);
        self.text.push(b'"');
    }

    /// A number, or `true`, `false` and `null`.
    pub fn add(&mut self, key: &'static str, value: impl std::fmt::Display) {
        self.entry(Some(key));
        self.text.extend(value.to_string().bytes());
    }

    pub fn into_text(self) -> Vec<u8> {
        self.text
    }
}

/// `printf("%.*g")`
pub fn format_g(value: f64, precision: usize) -> String {
    let scientific = format!("{value:.*e}", precision - 1);
    let Some((digits, exponent)) = scientific.split_once('e') else {
        return scientific;
    };
    let exponent: i32 = exponent.parse().expect("the exponent is a number");
    let trim = |text: &str| match text.contains('.') {
        true => text.trim_end_matches('0').trim_end_matches('.').to_string(),
        false => text.to_string(),
    };
    if exponent < -4 || exponent >= precision as i32 {
        let sign = if exponent < 0 { '-' } else { '+' };
        return format!("{}e{sign}{:02}", trim(digits), exponent.abs());
    }
    trim(&format!("{value:.*}", (precision as i32 - 1 - exponent) as usize))
}

#[cfg(test)]
mod tests {
    #[test]
    fn format_g() {
        let cases = [
            (0.0, "0"),
            (1.05, "1.05"),
            (123_456.7, "123457"),
            (1_234_567.0, "1.23457e+06"),
            (1e-5, "1e-05"),
        ];
        for (value, text) in cases {
            assert_eq!(super::format_g(value, 6), text);
        }
    }
}
