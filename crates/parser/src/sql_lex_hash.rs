// Copyright (c) 2015, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/sql_lex_hash.cc and sql/lex_symbol.h. The keywords themselves are in lex.txt.

//! Finds keywords.

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Group {
    /// `SG_KEYWORDS`
    Keywords,
    /// `SG_FUNCTIONS`: only a keyword if a parenthesis follows.
    Functions,
    /// `SG_HINTABLE_KEYWORDS`
    HintableKeywords,
    /// `SG_HINTS`: only within optimizer hints.
    Hints,
}

/// `SYMBOL`
#[derive(Debug)]
pub struct Symbol {
    pub name: &'static str,
    pub tok: u32,
    pub group: Group,
}

include!(concat!(env!("OUT_DIR"), "/keywords.rs"));

/// All of them, in the order of `sql/lex.h`.
pub fn symbols() -> &'static [Symbol] {
    &SYMBOLS
}

/// The same function as `hash` in `build/keywords.rs`.
fn hash(hint: bool, name: &[u8]) -> usize {
    let start = name.len() as u32 * 2 + hint as u32;
    let h = name.iter().fold(start, |h, c| {
        h.wrapping_mul(0x0100_0193) ^ c.to_ascii_uppercase() as u32
    });
    (h ^ h >> 15) as usize % SLOTS.len()
}

fn get(hint: bool, name: &[u8]) -> Option<&'static Symbol> {
    if name.len() > LONGEST {
        return None;
    }
    let mut at = hash(hint, name);
    while SLOTS[at] != 0 {
        let symbol = &SYMBOLS[SLOTS[at] as usize - 1];
        if (symbol.group == Group::Hints) == hint && symbol.name.as_bytes().eq_ignore_ascii_case(name) {
            return Some(symbol);
        }
        at = (at + 1) % SLOTS.len();
    }
    None
}

/// `Lex_hash::sql_keywords`
pub fn sql_keyword(name: &[u8]) -> Option<&'static Symbol> {
    get(false, name).filter(|s| s.group != Group::Functions)
}

/// `is_keyword`: a name that must be quoted.
pub fn is_keyword(name: &[u8]) -> bool {
    sql_keyword(name).is_some()
}

/// `Lex_hash::sql_keywords_and_funcs`
/// `is_lex_native_function`
pub fn is_lex_native_function(name: &[u8]) -> bool {
    sql_keyword_or_func(name).is_some()
}

pub fn sql_keyword_or_func(name: &[u8]) -> Option<&'static Symbol> {
    get(false, name)
}

/// `Lex_hash::hint_keywords`
pub fn hint_keyword(name: &[u8]) -> Option<&'static Symbol> {
    get(true, name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_keyword_is_found() {
        for s in &SYMBOLS {
            let name = s.name.to_ascii_lowercase();
            let found = get(s.group == Group::Hints, name.as_bytes()).unwrap();
            assert_eq!((found.name, found.tok), (s.name, s.tok));
            assert_eq!(
                sql_keyword(name.as_bytes()).is_some(),
                sql_keyword_or_func(name.as_bytes()).is_some_and(|s| s.group != Group::Functions)
            );
            assert!(get(false, format!("{name}_").as_bytes()).is_none());
        }
        assert!(hint_keyword(b"select").is_none() && sql_keyword(b"count").is_none() && sql_keyword(b"").is_none());
    }
}
