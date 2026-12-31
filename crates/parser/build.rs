//! Makes the parsers from their grammar files.

#[path = "build/bison/mod.rs"]
mod bison;

use std::path::Path;

fn main() {
    println!("cargo::rerun-if-changed=build.rs");
    println!("cargo::rerun-if-changed=build");
    let out = std::env::var("OUT_DIR").unwrap();
    for file in ["tests/calc.yy"] {
        println!("cargo::rerun-if-changed={file}");
        let text = std::fs::read_to_string(file).unwrap();
        let name = Path::new(file).file_stem().unwrap().to_str().unwrap();
        std::fs::write(
            format!("{out}/{name}.rs"),
            bison::emit::emit(&bison::Grammar::read(&text)),
        )
        .unwrap();
    }
}
