// Copyright (c) 2015, 2026, Oracle and/or its affiliates.

//! Documents as MySQL stores, prints, compares and searches them; `tools/json_cases.py` asks it.

use json::{
    JsonDom, JsonPath, JsonRef, JsonWrapper, Shadow, Value, clone_without_autowrapping, parse, parse_binary, parse_path,
};
use std::cmp::Ordering;

struct Checks {
    done: usize,
    differ: Vec<String>,
}

impl Checks {
    fn same(&mut self, what: &str, mysql: &str, ours: &str) {
        self.done += 1;
        if mysql != ours {
            let cut = |s: &str| s.chars().take(200).collect::<String>();
            self.differ
                .push(format!("{what}\n  MySQL {}\n  ours  {}", cut(mysql), cut(ours)));
        }
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn unhex(text: &str) -> Vec<u8> {
    let digits = |at: usize| u8::from_str_radix(&text[at..at + 2], 16).expect("two digits");
    (0..text.len()).step_by(2).map(digits).collect()
}

fn text(value: JsonRef) -> String {
    let mut buf = Vec::new();
    value.to_string(&mut buf, true, usize::MAX).expect("it can be printed");
    String::from_utf8(buf).expect("it is utf8")
}

fn binary(value: JsonRef) -> Vec<u8> {
    let mut buf = Vec::new();
    value.to_binary(&mut buf).expect("it can be written");
    buf
}

/// The text of a string of SQL.
fn unquoted(literal: &str) -> Option<String> {
    let inner = literal.strip_prefix('\'')?.strip_suffix('\'')?;
    Some(
        inner
            .replace("\\\\", "\u{1}")
            .replace("\\t", "\t")
            .replace('\u{1}', "\\")
            .replace("''", "'"),
    )
}

/// `JSON_EXTRACT` of one path.
fn extract(mut doc: JsonWrapper, path: &JsonPath) -> Option<String> {
    let hits = doc.seek(&path.legs, true, false).expect("it is JSON");
    if path.can_match_many() {
        let hits = hits.iter().map(|h| h.to_dom().expect("it is JSON")).collect();
        return Some(JsonDom::Array(hits))
            .filter(|a| JsonRef::Dom(a).length() > 0)
            .map(|a| text(JsonRef::Dom(&a)));
    }
    hits.first().map(|h| text(*h))
}

#[test]
fn json() {
    let mut checks = Checks {
        done: 0,
        differ: Vec::new(),
    };
    let mut documents: Vec<Vec<u8>> = Vec::new();
    for line in include_str!("json.tsv").lines() {
        let fields: Vec<&str> = line.split('\t').collect();
        match fields[0] {
            "D" => {
                let what = fields[1];
                let parsed = unquoted(what).map(|t| parse(t.as_bytes()).expect("it is JSON"));
                let Some(bytes) = parsed
                    .as_ref()
                    .map(|dom| binary(JsonRef::Dom(dom)))
                    .or_else(|| (fields[3].len() > 6).then(|| unhex(fields[3])))
                else {
                    // Long ones, of which the length is known: they are built below.
                    documents.push(long_document(what));
                    checks.same(what, fields[3], &documents.last().expect("pushed").len().to_string());
                    continue;
                };
                checks.same(what, fields[3], &hex(&bytes));
                let value = JsonRef::Binary(parse_binary(&bytes));
                let dom = value.to_dom().expect("it is JSON");
                for form in [value, JsonRef::Dom(&dom)] {
                    if !fields[2].is_empty() {
                        checks.same(what, fields[2], &text(form));
                        let mut pretty = Vec::new();
                        form.to_pretty_string(&mut pretty, usize::MAX)
                            .expect("it can be printed");
                        checks.same(what, fields[4], &hex(&pretty).to_uppercase());
                    }
                    checks.same(what, fields[5], &form.depth().to_string());
                    checks.same(what, fields[6], &form.length().to_string());
                    checks.same(what, fields[3], &hex(&binary(form)));
                }
                documents.push(bytes);
            }
            "O" | "C" => {
                let number: usize = fields[1].parse().expect("a number");
                let a = JsonRef::Binary(parse_binary(&documents[number]));
                let a_dom = a.to_dom().expect("it is JSON");
                let mut ours = [String::new(), String::new()];
                for b in &documents {
                    let b = JsonRef::Binary(parse_binary(b));
                    let b_dom = b.to_dom().expect("it is JSON");
                    let pairs = [(a, JsonRef::Dom(&b_dom)), (JsonRef::Dom(&a_dom), b)];
                    for (ours, (a, b)) in ours.iter_mut().zip(pairs) {
                        let order = a.compare(b, None);
                        ours.push(match order {
                            _ if fields[0] == "C" => (b'0' + json::json_wrapper_contains(a, b) as u8) as char,
                            Ordering::Less => '<',
                            Ordering::Equal => '=',
                            Ordering::Greater => '>',
                        });
                        if fields[0] == "O" && order.is_eq() {
                            assert_eq!(a.make_hash_key(1), b.make_hash_key(1), "{a:?} {b:?}");
                        }
                        // The order of scalars is that of their keys.
                        if fields[0] == "O" && a.is_scalar() && b.is_scalar() {
                            let (mut k, mut l) = ([0; 200], [0; 200]);
                            let (n, m) = (a.make_sort_key(&mut k).0, b.make_sort_key(&mut l).0);
                            let digits = |v: JsonRef| text(v).trim_start_matches(['-', '0', '.']).len();
                            if digits(a) < 16 && digits(b) < 16 {
                                assert_eq!(k[..n].cmp(&l[..m]), order, "{} {}", text(a), text(b));
                            }
                        }
                    }
                }
                ours.iter()
                    .for_each(|ours| checks.same(&format!("{} {number}", fields[0]), fields[2], ours));
            }
            "P" => {
                let path = match parse_path(fields[1].as_bytes()) {
                    Ok(path) => path,
                    Err(at) => {
                        checks.same(fields[1], fields[2..].first().unwrap_or(&""), &format!("!{at}"));
                        continue;
                    }
                };
                let mut printed = Vec::new();
                path.write(&mut printed);
                assert_eq!(parse_path(&printed).as_ref(), Ok(&path));
                let ours = |dom: bool| {
                    let found = documents.iter().take(63).enumerate().filter_map(|(i, doc)| {
                        let doc = JsonRef::Binary(parse_binary(doc));
                        let doc = if dom {
                            JsonWrapper::Owned(doc.to_dom()?)
                        } else {
                            JsonWrapper::Ref(doc)
                        };
                        Some(format!("{i}:{}", extract(doc, &path)?))
                    });
                    found.collect::<Vec<_>>().join("\t")
                };
                checks.same(fields[1], &fields[2..].join("\t"), &ours(false));
                checks.same(fields[1], &fields[2..].join("\t"), &ours(true));
            }
            "A" => change(&mut checks, &fields),
            _ => unreachable!("no such line"),
        }
    }
    let n = checks.differ.len();
    assert!(
        n == 0,
        "{n} of {} differ:\n{}",
        checks.done,
        checks.differ[..n.min(20)].join("\n")
    );
    assert!(checks.done > 1000);
}

fn change(checks: &mut Checks, fields: &[&str]) {
    let what = fields[1..5].join(" ");
    let document = unhex(fields[1]);
    let path = parse_path(fields[3].as_bytes()).expect("a path");
    let value = match fields[4] {
        "JSON_ARRAY(5)" => "[5]".to_string(),
        value => value.replace('\'', "\""),
    };
    let mut doc = JsonWrapper::from(parse_binary(&document));
    let path = clone_without_autowrapping(&path, &mut doc).expect("it is JSON");
    let mut shadow = Shadow::new(&document);
    if fields[2] == "D" {
        shadow.remove(&path);
    } else {
        let value = parse(value.as_bytes()).expect("a value");
        let done = shadow
            .update(&path, JsonRef::Dom(&value), fields[2] == "R")
            .expect("no error");
        if done.is_none() {
            // The document has to be written anew.
            let mut dom = JsonRef::Binary(parse_binary(&document)).to_dom().expect("it is JSON");
            let Some(place) = dom.seek_exact_mut(&path.legs) else {
                // A value that becomes an array, or a new one: `JSON_SET` does that, not this crate.
                return;
            };
            *place = value;
            shadow = Shadow::new(&binary(JsonRef::Dom(&dom)));
        }
    }
    checks.same(&what, fields[6], &hex(&shadow.document));
    let changed: Value = parse_binary(&shadow.document);
    checks.same(&what, fields[5], &text(JsonRef::Binary(changed)));
    checks.same(&what, fields[7], &changed.free_space().expect("it is JSON").to_string());
    // Outside of what has been noted nothing differs.
    let mut old = document.clone();
    if old.len() == shadow.document.len() {
        for diff in &shadow.diffs {
            let range = diff.offset..diff.offset + diff.length;
            old[range.clone()].copy_from_slice(&shadow.document[range]);
        }
        assert_eq!(old, shadow.document, "{what}");
    }
}

/// The documents of the generator that are too long to stand in the file.
fn long_document(what: &str) -> Vec<u8> {
    let mut text = what.replace("JSON_ARRAY(", "[").replace("JSON_OBJECT(", "{");
    while let Some(at) = text.find("REPEAT('") {
        let c = text[at + 8..].chars().next().expect("a letter");
        let end = at + text[at..].find(')').expect("its end");
        let n: usize = text[at + 12..end].trim().parse().expect("a number");
        text.replace_range(at..=end, &format!("\"{}\"", c.to_string().repeat(n)));
    }
    let mut open = Vec::new();
    let mut out = String::new();
    for c in text
        .replace("'b',", "'b':")
        .replace("'a',", "'a':")
        .replace("'c',", "'c':")
        .replace('\'', "\"")
        .chars()
    {
        match c {
            '[' | '{' => open.push(c),
            ')' => {
                out.push(if open.pop() == Some('[') { ']' } else { '}' });
                continue;
            }
            _ => {}
        }
        out.push(c);
    }
    binary(JsonRef::Dom(&parse(out.as_bytes()).expect("it is JSON")))
}
