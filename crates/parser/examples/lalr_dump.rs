//! Writes down the automaton that the build script makes of a grammar file, for `tools/compare_with_bison.py`.
//!
//! `cargo run -p parser --example lalr_dump -- FILE.yy`

#[allow(dead_code)]
#[path = "../build/bison/mod.rs"]
mod bison;

use bison::tables::Action;
use std::io::Write;

fn main() -> std::io::Result<()> {
    let file = std::env::args().nth(1).expect("a grammar file");
    let start = std::time::Instant::now();
    let g = bison::Grammar::read(&String::from_utf8_lossy(&std::fs::read(file)?));
    let automaton = bison::lr0::build(&g);
    let states = bison::lalr::build(&g, &automaton);
    let rows = bison::tables::rows(&g, &states);
    let tables = bison::tables::pack(&g, &automaton, &rows);
    eprintln!(
        "{} table entries, {} ms",
        tables.table.len(),
        start.elapsed().as_millis()
    );

    let mut out = std::io::BufWriter::new(std::io::stdout().lock());
    let name = |s: usize| &g.symbols[s].name;
    for (i, rule) in g.rules.iter().enumerate() {
        write!(out, "rule {i} {}", name(rule.lhs))?;
        for &s in &rule.rhs {
            write!(out, " {}", name(s))?;
        }
        writeln!(out)?;
    }
    for (i, state) in states.iter().enumerate() {
        writeln!(out, "state {i} {} {}", state.shift_reduce, state.reduce_reduce)?;
        for &(symbol, next) in automaton.states[i].transitions.iter().filter(|&&(s, _)| s >= g.ntokens) {
            writeln!(out, "{} goto {next}", name(symbol))?;
        }
        for &(token, action) in &rows[i].actions {
            match action {
                Action::Shift(next) => writeln!(out, "{} shift {next}", name(token))?,
                Action::Reduce(rule) => writeln!(out, "{} reduce {rule}", name(token))?,
                Action::Error => writeln!(out, "{} error -", name(token))?,
            }
        }
        if let Some(rule) = rows[i].default {
            writeln!(out, "$default reduce {rule}")?;
        }
    }
    Ok(())
}
