// Copyright (c) 2014, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/dd/properties.cc, sql/dd/impl/properties_impl.cc.

use std::collections::BTreeMap;
use std::fmt::Display;
use std::str::FromStr;

/// `Properties`: options that have no member of their own, as `key=value;…` with the keys in order.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Properties(BTreeMap<String, String>);

fn escape(to: &mut String, text: &str) {
    for c in text.chars() {
        if matches!(c, '\\' | '=' | ';') {
            to.push('\\');
        }
        to.push(c);
    }
}

impl Properties {
    /// Every key and value
    pub(crate) fn texts(&self) -> impl Iterator<Item = &String> {
        self.0.iter().flat_map(|(key, value)| [key, value])
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn exists(&self, key: &str) -> bool {
        self.0.contains_key(key)
    }

    /// The value as the type that it is asked for; `None` when it is not there or not of this type.
    pub fn get<T: FromStr>(&self, key: &str) -> Option<T> {
        self.0.get(key)?.parse().ok()
    }

    pub fn get_str(&self, key: &str) -> Option<&str> {
        self.0.get(key).map(String::as_str)
    }

    /// A flag is stored as 0 or 1.
    pub fn get_bool(&self, key: &str) -> Option<bool> {
        self.get::<i64>(key).map(|v| v != 0)
    }

    pub fn set(&mut self, key: &str, value: impl Display) {
        self.0.insert(key.into(), value.to_string());
    }

    pub fn set_bool(&mut self, key: &str, value: bool) {
        self.set(key, u8::from(value));
    }

    pub fn remove(&mut self, key: &str) {
        self.0.remove(key);
    }

    pub fn iter(&self) -> impl Iterator<Item = (&str, &str)> {
        self.0.iter().map(|(k, v)| (k.as_str(), v.as_str()))
    }

    pub fn raw_string(&self) -> String {
        let mut out = String::new();
        for (key, value) in &self.0 {
            escape(&mut out, key);
            out.push('=');
            escape(&mut out, value);
            out.push(';');
        }
        out
    }

    /// `parse_properties`: `None` when a pair has no key or no `=`.
    pub fn parse(text: &str) -> Option<Properties> {
        let mut map = BTreeMap::new();
        let mut chars = text.chars();
        let mut part = |end: char| -> Option<(String, bool)> {
            let mut out = String::new();
            loop {
                match chars.next() {
                    None => return Some((out, false)),
                    Some(c) if c == end => return Some((out, true)),
                    Some('\\') => out.push(chars.next()?),
                    Some('=' | ';') => return None,
                    Some(c) => out.push(c),
                }
            }
        };
        loop {
            let (key, equals) = part('=')?;
            if !equals {
                return key.trim().is_empty().then_some(Properties(map));
            }
            let (value, _) = part(';')?;
            if key.trim().is_empty() {
                return None;
            }
            map.insert(key.trim().into(), value.trim().into());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The texts of unittest/gunit/dd_properties-t.cc.
    #[test]
    fn pairs_are_read_and_written() {
        for (text, wanted) in [
            ("", Some("")),
            ("a=b;c=d", Some("a=b;c=d;")),
            ("b=1;a=2;b=3;", Some("a=2;b=3;")),
            (r"a\=b=c\;d\\;", Some(r"a\=b=c\;d\\;")),
            ("a=;", Some("a=;")),
            ("a", None),
            ("=b", None),
            ("a=b=c", None),
        ] {
            let read = Properties::parse(text).map(|p| p.raw_string());
            assert_eq!(read.as_deref(), wanted, "{text}");
        }
        let mut p = Properties::default();
        p.set("n", 7);
        p.set_bool("flag", true);
        assert_eq!(
            (p.get::<u32>("n"), p.get_bool("flag"), p.get::<u32>("x")),
            (Some(7), Some(true), None)
        );
    }
}
