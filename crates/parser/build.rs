//! Makes the parsers from their grammar files.

#[path = "build/bison/mod.rs"]
mod bison;
#[path = "build/keywords.rs"]
mod keywords;

use std::path::Path;

fn main() {
    println!("cargo::rerun-if-changed=build.rs");
    println!("cargo::rerun-if-changed=build");
    let out = std::env::var("OUT_DIR").unwrap();
    let write = |name: &str, text: String| std::fs::write(format!("{out}/{name}.rs"), text).unwrap();
    // The grammars, by path.
    let read = |file: &str| {
        println!("cargo::rerun-if-changed={file}");
        let grammar = bison::Grammar::read(&std::fs::read_to_string(file).unwrap());
        let name = Path::new(file).file_stem().unwrap().to_str().unwrap();
        write(name, bison::emit::emit(&grammar));
        grammar
    };
    read("tests/calc.yy");
    let hints = read("src/sql_hints.yy");
    let sql = read("src/sql_yacc.yy");
    println!("cargo::rerun-if-changed=src/lex.txt");
    let list = std::fs::read_to_string("src/lex.txt").unwrap();
    write("keywords", keywords::emit(&list, &sql, &hints));
}
