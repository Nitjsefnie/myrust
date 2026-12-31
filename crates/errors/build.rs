// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, utilities/comp_err.cc: reads the message files and writes them as Rust.

use std::fmt::Write;

struct Message {
    code: u32,
    name: String,
    sqlstate: String,
    odbc: String,
    texts: Vec<(String, String)>,
}

fn unescape(text: &str) -> String {
    let mut out = String::new();
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('n') => out.push('\n'),
            Some(d @ '0'..='7') => {
                let mut n = d.to_digit(8).unwrap();
                for _ in 0..2 {
                    match chars.as_str().chars().next().and_then(|c| c.to_digit(8)) {
                        Some(d) => {
                            n = n * 8 + d;
                            chars.next();
                        }
                        None => break,
                    }
                }
                out.push(char::from_u32(n).unwrap());
            }
            Some(c) => out.push(c),
            None => {}
        }
    }
    out
}

fn read(path: &str, first: u32, languages: &mut Vec<(String, String, String)>) -> Vec<Message> {
    println!("cargo:rerun-if-changed={path}");
    let text = std::fs::read_to_string(path).unwrap();
    let mut messages: Vec<Message> = Vec::new();
    let mut next = first;
    for line in text.lines() {
        let word = line.split_whitespace().next().unwrap_or("");
        if word.is_empty() || word.starts_with('#') {
        } else if word == "languages" {
            // long=short charset, …;
            for l in line["languages".len()..].trim().trim_end_matches(';').split(',') {
                let (names, charset) = l.trim().split_once(' ').unwrap();
                let (long, short) = names.split_once('=').unwrap();
                languages.push((long.into(), short.into(), charset.trim().into()));
            }
        } else if word == "default-language" || word == "reserved-error-section" {
        } else if word == "start-error-number" {
            next = line.split_whitespace().nth(1).unwrap().parse().unwrap();
        } else if line.starts_with(char::is_whitespace) {
            let (language, rest) = line.trim().split_once(char::is_whitespace).unwrap();
            let rest = rest.trim();
            let text = &rest[rest.find('"').unwrap() + 1..rest.rfind('"').unwrap()];
            messages
                .last_mut()
                .unwrap()
                .texts
                .push((language.into(), unescape(text)));
        } else {
            let mut words = line.split_whitespace();
            let name = words.next().unwrap().to_string();
            let sqlstate = words.next().unwrap_or("").to_string();
            let odbc = words.next().unwrap_or("").to_string();
            messages.push(Message {
                code: next,
                name,
                sqlstate,
                odbc,
                texts: Vec::new(),
            });
            next += 1;
        }
    }
    messages
}

fn main() {
    let mut languages = Vec::new();
    let mut messages = read("messages_to_clients.txt", 1000, &mut languages);
    messages.extend(read("messages_to_error_log.txt", 10000, &mut languages));
    let mut out = String::new();
    for m in messages.iter().filter(|m| !m.name.starts_with("OBSOLETE_")) {
        writeln!(out, "pub const {}: u32 = {};", m.name, m.code).unwrap();
    }
    writeln!(out, "pub static LANGUAGES: &[(&str, &str, &str)] = &{languages:?};").unwrap();
    messages.sort_by_key(|m| m.code);
    writeln!(out, "pub static MESSAGES: &[Message] = &[").unwrap();
    for m in &messages {
        writeln!(
            out,
            "Message {{ code: {}, name: {:?}, sqlstate: {:?}, odbc: {:?}, texts: &{:?} }},",
            m.code, m.name, m.sqlstate, m.odbc, m.texts
        )
        .unwrap();
    }
    writeln!(out, "];").unwrap();
    std::fs::write(
        std::path::Path::new(&std::env::var("OUT_DIR").unwrap()).join("messages.rs"),
        out,
    )
    .unwrap();
}
