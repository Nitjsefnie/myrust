//! Says what the parser says to statements: `syntax FILE [prepare]`, a statement between NUL and NUL, each after its
//! `sql_mode` (a number) and a tab; `prepare` reads them as statements to be prepared. Writes for each one line: `ok`, or the error's number and message.

use parser::{ParserOptions, parse};
use std::io::Write;

fn main() {
    let file = std::fs::read(std::env::args().nth(1).expect("a file")).unwrap();
    let prepare = std::env::args().nth(2).is_some();
    let mut out = std::io::BufWriter::new(std::io::stdout().lock());
    for entry in file.split(|&c| c == 0).filter(|entry| !entry.is_empty()) {
        let tab = entry.iter().position(|&c| c == b'\t').expect("a tab");
        let options = ParserOptions {
            sql_mode: std::str::from_utf8(&entry[..tab]).unwrap().parse().unwrap(),
            multi_statements: !prepare,
            prepare,
            ..Default::default()
        };
        let text = match parse(&entry[tab + 1..], &options) {
            Ok(parsed) => parsed.warnings.iter().fold(b"ok".to_vec(), |mut text, w| {
                text.extend(format!("; {} ", w.message.code).bytes());
                text.extend(w.message.to_text());
                text
            }),
            Err(e) => [format!("{} ", e.message.code).as_bytes(), &e.message.to_text()].concat(),
        };
        let line = text
            .escape_ascii()
            .to_string()
            .replace("\\'", "'")
            .replace("\\\"", "\"");
        writeln!(out, "{line}").unwrap();
    }
}
