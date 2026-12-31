// Copyright (c) 2026, Oracle and/or its affiliates.

//! Statements on which the scanner decides, with the answers of MySQL 9.7.4.

use parser::sql_mode::*;
use parser::{ParserOptions, parse};

/// What is said about a statement: the text after "near", or `ok` and the warnings after the first 40 bytes.
fn answer(sql_mode: u64, text: &[u8]) -> String {
    let options = ParserOptions {
        sql_mode,
        multi_statements: true,
        ..Default::default()
    };
    let string = |bytes: Vec<u8>| String::from_utf8(bytes).unwrap();
    match parse(text, &options) {
        Ok(parsed) => parsed.warnings.iter().fold("ok".to_owned(), |all, w| {
            format!("{all}; {} {}", w.message.code, string(w.message.to_text()))
        }),
        Err(e) => {
            assert_eq!(e.message.code, 1064);
            let text = string(e.message.to_text());
            text.split_once(" near ").unwrap().1.to_owned()
        }
    }
}

#[test]
fn errors_are_shown_where_mysql_shows_them() {
    let cases: &[(u64, &str, &str)] = &[
        // Strings, names, numbers.
        (0, "select 'it''s \\' \\n' x y z", "'y z' at line 1"),
        (0, "select 'abc", "''abc' at line 1"),
        (0, "select `a", "'`a' at line 1"),
        (0, "select 0x1g", "ok"),
        (0, "select x'123'", "'x'123'' at line 1"),
        (0, "select x'12' b'01' 1", "'b'01' 1' at line 1"),
        (0, "select 1e+", "'' at line 1"),
        (0, "select 1.e5, .5", "ok"),
        (0, "select 1a, 1ee5 1e 1", "'1' at line 1"),
        (0, "select 1..2", "'.2' at line 1"),
        (0, "select a.select, t.1a, t.1 )", "')' at line 1"),
        (0, "select a . b . select", "'select' at line 1"),
        (0, "select a.b.c.d", "'.d' at line 1"),
        (0, "select $a$x$a$ )", "'$a$x$a$ )' at line 1"),
        (0, "select $$x", "'$$x' at line 1"),
        (0, "select _foo'x' z z", "'z z' at line 1"),
        (0, "select N'abc", "'N'abc' at line 1"),
        (0, "select '€' 😀 )", "')' at line 1"),
        (0, "select 'é' é €x ü )", "'€x ü )' at line 1"),
        // Comments.
        (0, "select 1 --2", "ok"),
        (0, "select 1 --\t2 3\n)", "')' at line 2"),
        (0, "select 1 # x\n) y", "') y' at line 2"),
        (0, "select /* a */ 1 /* b", "'/* b' at line 1"),
        (0, "select /*!80000 1+ */ 2 )", "')' at line 1"),
        (0, "select /*!99999 1 )", "'/*!99999 1 )' at line 1"),
        (0, "select 1 /*!80000 , 2 ) */", "') */' at line 1"),
        (0, "select 1/*!80000*/2", "'2' at line 1"),
        (0, "select 1/*!080000 +*/2 3 4", "'3 4' at line 1"),
        (0, "/*!80000 select */ 1 */", "'/' at line 1"),
        // Variables.
        (0, "select @@ a", "' a' at line 1"),
        (0, "select @@`a` b c", "'c' at line 1"),
        (0, "select @a:=1 2 3", "'2 3' at line 1"),
        // Tokens that need a look ahead, or the character after them.
        (0, "select a from t group by a with rollup )", "')' at line 1"),
        (0, "select a from t with )", "'with )' at line 1"),
        (0, "select count (1) )", "')' at line 1"),
        (MODE_IGNORE_SPACE, "select count (1), count )", "')' at line 1"),
        (0, "select ?", "'?' at line 1"),
        // Modes.
        (
            MODE_ANSI_QUOTES,
            "select \"a\"\"b\" \"c\" \"d\" x",
            "'\"d\" x' at line 1",
        ),
        (MODE_NO_BACKSLASH_ESCAPES, "select 'a\\' b c d", "'c d' at line 1"),
        // Hints: an error in them is a warning.
        (
            0,
            "select /*+ BKA(t1 */ 1",
            "ok; 1064 Optimizer hint syntax error near '*/' at line 1",
        ),
        (
            0,
            "select\n /*+ QB_NAME(a.b) */ 1",
            "ok; 1064 Optimizer hint syntax error near '.b) */ 1' at line 2",
        ),
        (
            0,
            "select /*+ MAX_EXECUTION_TIME(99999999999) */ 1",
            "ok; 1064 Unsupported MAX_EXECUTION_TIME near ') */ 1' at line 1",
        ),
        (0, "select /*+ BKA(t1)", "'/*+ BKA(t1)' at line 1"),
        (0, "select 1 /*+ BKA(t) */ 2 3", "'2 3' at line 1"),
    ];
    for (sql_mode, text, expected) in cases {
        assert_eq!(answer(*sql_mode, text.as_bytes()), *expected, "{text}");
    }
    assert_eq!(answer(0, b"select a\0b"), "'' at line 1");
    let many = format!("select {}1", "1+".repeat(20000));
    assert_eq!(answer(0, many.as_bytes()), "ok");
}

#[test]
fn statements_are_split_and_comments_for_later_versions_changed() {
    let options = ParserOptions {
        multi_statements: true,
        ..Default::default()
    };
    let text = b"select 1; select /*!99999 2 /* n */ */ /*!80000 3*/";
    let next = parse(text, &options).unwrap().next_statement.unwrap();
    assert_eq!(&text[next..], b" select /*!99999 2 /* n */ */ /*!80000 3*/");
    let parsed = parse(&text[next..], &options).unwrap();
    assert_eq!(parsed.next_statement, None);
    let mut changed = text[next..].to_vec();
    for (at, byte) in parsed.patches {
        changed[at as usize] = byte;
    }
    assert_eq!(changed, b" select /* 99999 2 (* n *) */ /*!80000 3*/");
    let mut cpp = Vec::new();
    parsed.cpp.append(&text[next..], 0, u32::MAX, &mut cpp);
    assert_eq!(cpp, b" select   3 ");
    assert!(parse(b"select 1; select 2", &ParserOptions::default()).is_err());
}
