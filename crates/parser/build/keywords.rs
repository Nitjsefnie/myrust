//! Makes the table of keywords from `src/lex.txt`: what `sql/gen_lex_hash.cc` does for MySQL.

use crate::bison::Grammar;
use std::collections::HashMap;
use std::fmt::Write;

/// Slots of the hash table: many more than keywords, so that a name that is none of them is refused at the first look.
const SLOTS: usize = 4096;

/// The same function as `hash` in `src/sql_lex_hash.rs`.
fn hash(hint: bool, name: &str) -> usize {
    let start = name.len() as u32 * 2 + hint as u32;
    let h = name.bytes().fold(start, |h, c| {
        h.wrapping_mul(0x0100_0193) ^ c.to_ascii_uppercase() as u32
    });
    (h ^ h >> 15) as usize % SLOTS
}

pub fn emit(list: &str, sql: &Grammar, hints: &Grammar) -> String {
    let numbers = |g: &Grammar| -> HashMap<String, u32> {
        g.symbols[..g.ntokens]
            .iter()
            .map(|s| (s.name.clone(), s.number.unwrap()))
            .collect()
    };
    let (sql, hints) = (numbers(sql), numbers(hints));
    let mut symbols = String::new();
    let mut slots = vec![0u16; SLOTS];
    let mut count = 0;
    let mut longest = 0;
    for line in list.lines().filter(|l| !l.starts_with('#') && !l.is_empty()) {
        let [group, name, token] = line.split(' ').collect::<Vec<_>>()[..] else {
            panic!("keywords: {line}")
        };
        let number = if group == "H" { &hints } else { &sql }
            .get(token)
            .unwrap_or_else(|| panic!("keywords: no token {token}"));
        let group_name = match group {
            "K" => "Keywords",
            "O" => "HintableKeywords",
            "F" => "Functions",
            "H" => "Hints",
            _ => panic!("keywords: group {group}"),
        };
        writeln!(
            symbols,
            "Symbol {{ name: {name:?}, tok: {number}, group: Group::{group_name} }},"
        )
        .unwrap();
        count += 1;
        longest = longest.max(name.len());
        let mut at = hash(group == "H", name);
        while slots[at] != 0 {
            at = (at + 1) % SLOTS;
        }
        slots[at] = count;
    }
    format!(
        "// Generated from src/lex.txt by the build script.\n\
         const LONGEST: usize = {longest};\n\
         static SYMBOLS: [Symbol; {count}] = [\n{symbols}];\n\
         static SLOTS: [u16; {SLOTS}] = {slots:?};\n"
    )
}
