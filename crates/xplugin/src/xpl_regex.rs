// Copyright (c) 2016, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, plugin/x/src/xpl_regex.cc.

//! Regular expressions that the plugin itself has: a text matches as a whole, and the case of its letters does not count.

use crate::xpl_error::lossy;
use item::regexp_engine::{Limits, Regexp, UREGEX_CASE_INSENSITIVE};
use parking_lot::Mutex;

pub struct Regex(Mutex<Regexp>);

fn codepoints(text: &str) -> Vec<u32> {
    text.chars().map(u32::from).collect()
}

impl Regex {
    /// Of an expression that stands in the program
    pub fn new(pattern: &str) -> Regex {
        let whole = codepoints(&format!(r"\A(?:{pattern})\z"));
        let compiled = Regexp::new(&whole, UREGEX_CASE_INSENSITIVE);
        Regex(Mutex::new(
            compiled.unwrap_or_else(|_| panic!("a good expression: {pattern}")),
        ))
    }

    pub fn matches(&self, value: &[u8]) -> bool {
        self.groups(value).is_some()
    }

    /// `match_groups`: what each group has matched, the whole first
    pub fn groups(&self, value: &[u8]) -> Option<Vec<String>> {
        const LIMITS: Limits = Limits {
            time: 0,
            stack: 8_000_000,
        };
        let value: Vec<char> = lossy(value).chars().collect();
        let codes: Vec<u32> = value.iter().map(|c| u32::from(*c)).collect();
        let places = self.0.lock().find(&codes, 0, 1, LIMITS).ok().flatten()?;
        let group = |place: &[Option<usize>]| match place {
            [Some(start), Some(end)] => value[*start..*end].iter().collect(),
            _ => String::new(),
        };
        Some(places.chunks(2).map(group).collect())
    }
}

#[test]
fn whole_texts() {
    use crate::admin_cmd_arguments::DOC_MEMBER_REGEX;
    let member = Regex::new(DOC_MEMBER_REGEX);
    for (path, fits) in [
        ("$", true),
        ("$.a", true),
        ("$._id[3].b$", true),
        ("$**.a[*]", true),
        ("$.\"a b\".c", true),
        ("$.*", true),
        ("a", false),
        ("$.", false),
        ("$.1a", false),
        ("$.a b", false),
        ("$**", false),
    ] {
        assert_eq!(member.matches(path.as_bytes()), fits, "{path}");
    }
}
