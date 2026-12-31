//! Tests the generator and the parser it makes, on `tests/calc.yy`. The answers are those of Bison 3.8's parser for
//! the same grammar with the actions in C.

use crate::bison::{Stack, Stop};
use crate::parse_location::{Pos, SymbolLocation};

#[allow(
    unused_variables,
    unused_mut,
    unused_assignments,
    unused_braces,
    dead_code,
    unreachable_code,
    clippy::all
)]
mod grammar {
    include!(concat!(env!("OUT_DIR"), "/calc.rs"));
}
use grammar::Value;

pub struct Calc<'a> {
    text: &'a str,
    pos: usize,
    pub out: Vec<String>,
}

impl Calc<'_> {
    pub fn at(&self, at: Pos) -> &str {
        &self.text[at.raw.range()]
    }

    fn lex(&mut self) -> Result<(u32, Value, Pos), String> {
        let rest = self.text[self.pos..].trim_start();
        self.pos = self.text.len() - rest.len();
        let word = rest.bytes().take_while(u8::is_ascii_alphanumeric).count();
        let (token, value) = match &rest[..word] {
            "" => (rest.bytes().next().unwrap_or(0) as u32, Value::None),
            "if" => (grammar::IF, Value::None),
            "else" => (grammar::ELSE, Value::None),
            "fail" => (grammar::FAIL, Value::None),
            number => (grammar::NUM, Value::VI64(number.parse().unwrap())),
        };
        let start = self.pos;
        self.pos += word.max((token != 0 && word == 0) as usize);
        let place = SymbolLocation {
            start: start as u32,
            end: self.pos as u32,
        };
        Ok((token, value, Pos { cpp: place, raw: place }))
    }
}

fn run(text: &str, most: usize) -> (Result<(), Stop<String>>, Vec<String>) {
    let mut calc = Calc {
        text,
        pos: 0,
        out: Vec::new(),
    };
    let error = |calc: &mut Calc, at: Pos| {
        calc.out.push(format!("near '{}'", &calc.text[at.raw.start as usize..]));
        Ok(())
    };
    let result = Stack::default().parse(&grammar::YYTABLES, &mut calc, most, Calc::lex, grammar::reduce, error);
    (result, calc.out)
}

#[test]
fn a_generated_parser_does_what_its_grammar_says() {
    let cases: &[(&str, &[&str])] = &[
        (
            "1+2*3; 1-2-3; -2^2; 2^3^2;",
            &["7 at 1+2*3", "-4 at 1-2-3", "-4 at -2^2", "512 at 2^3^2"],
        ),
        ("(1+2) * 3 = 9;", &["1 at (1+2) * 3 = 9"]),
        ("1 < 2 < 3; 4;", &["near '< 3; 4;'", "error 0..9", "4 at 4"]),
        ("if 1: if 2: 3 else 4;", &["3 at 3", "not 2", "4 at 4", "}"]),
        (
            "[]; [ 1, 2+3 ];",
            &["sum 0 after 0, nothing at 1", "sum 6 after 1, nothing at 5"],
        ),
        (
            "1 1 + + ( ; 2;",
            &["1 at 1", "near '1 + + ( ; 2;'", "error 0..9", "2 at 2"],
        ),
        (
            "2 3 ; ; + ; 4;",
            &[
                "2 at 2",
                "near '3 ; ; + ; 4;'",
                "error 0..3",
                "error 6..7",
                "error 8..9",
                "4 at 4",
            ],
        ),
        ("fail; 3;", &["error 0..5", "3 at 3"]),
        ("; 1;", &["near '; 1;'", "error 0..1", "1 at 1"]),
    ];
    for (text, out) in cases {
        assert_eq!(
            run(text, 1000),
            (Ok(()), out.iter().map(|s| s.to_string()).collect()),
            "{text}"
        );
    }
    assert_eq!(
        run("fail fail; 1;", 1000),
        (Err(Stop::Abort("abort".to_owned())), vec![])
    );
    assert_eq!(run("1 +", 1000), (Err(Stop::Error), vec!["near ''".to_owned()]));
    assert_eq!(run("((((((((1))))))));", 10).0, Err(Stop::Overflow));
}
