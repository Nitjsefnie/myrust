// Copyright (c) 2015, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, plugin/x/src/query_string_builder.cc, plugin/x/src/query_formatter.cc, mysys/charset.cc (escape_string_for_mysql,
// escape_sql_quote), plugin/x/src/helper/to_string.h.

//! Statements made of text and values that a client sent.

use crate::xpl_error::{ER_X_CMD_NUM_ARGUMENTS, ErrorCode, Result};
use mysys::dtoa::{FLOATING_POINT_BUFFER, GcvtArg, my_gcvt};
use strings::my_charset_utf8mb4_0900_ai_ci;

/// `xpl::to_string` of a floating point number
pub fn gcvt(value: f64, arg: GcvtArg) -> Vec<u8> {
    const WIDTH: usize = 99;
    let mut text = [0; FLOATING_POINT_BUFFER];
    let (length, _) = my_gcvt(value, arg, WIDTH, &mut text);
    text[..length].to_vec()
}

/// `my_mbcharlen` of `utf8mb4`
fn mbcharlen(lead: u8) -> usize {
    match lead {
        ..0x80 => 1,
        0xC2..0xE0 => 2,
        0xE0..0xF0 => 3,
        0xF0..0xF8 => 4,
        _ => 0,
    }
}

/// The text between quotes: with `\` before what is special, or with each quote twice.
pub fn escape_string(out: &mut Vec<u8>, mut from: &[u8], no_backslash_escapes: bool) {
    while let Some((&c, rest)) = from.split_first() {
        let length = match c {
            ..0x80 => 0,
            _ => my_charset_utf8mb4_0900_ai_ci.mb_wc(from).0.max(0) as usize,
        };
        if length > 1 {
            out.extend_from_slice(&from[..length]);
            from = &from[length..];
            continue;
        }
        from = rest;
        if no_backslash_escapes {
            if c == b'\'' {
                out.push(c);
            }
            out.push(c);
            continue;
        }
        let escape = match c {
            0 => b'0',
            b'\n' => b'n',
            b'\r' => b'r',
            0x1A => b'Z',
            b'\\' | b'\'' | b'"' => c,
            // The start of a character that does not go on
            _ if mbcharlen(c) > 1 => c,
            _ => {
                out.push(c);
                continue;
            }
        };
        out.extend_from_slice(&[b'\\', escape]);
    }
}

#[derive(Clone, Debug, Default)]
pub struct QueryStringBuilder {
    text: Vec<u8>,
    pub no_backslash_escapes: bool,
}

impl QueryStringBuilder {
    pub fn new(no_backslash_escapes: bool) -> QueryStringBuilder {
        QueryStringBuilder {
            text: Vec::with_capacity(256),
            no_backslash_escapes,
        }
    }

    pub fn get(&self) -> &[u8] {
        &self.text
    }

    pub fn put(&mut self, text: impl AsRef<[u8]>) -> &mut Self {
        self.text.extend_from_slice(text.as_ref());
        self
    }

    fn put_doubled(&mut self, text: &[u8], quote: u8) -> &mut Self {
        self.text.push(quote);
        for &c in text {
            if c == quote {
                self.text.push(quote);
            }
            self.text.push(c);
        }
        self.text.push(quote);
        self
    }

    pub fn quote_identifier(&mut self, name: &[u8]) -> &mut Self {
        self.put_doubled(name, b'`')
    }

    pub fn quote_string(&mut self, text: &[u8]) -> &mut Self {
        self.text.push(b'\'');
        escape_string(&mut self.text, text, self.no_backslash_escapes);
        self.text.push(b'\'');
        self
    }

    /// Only the quotes are doubled.
    pub fn quote_json_string(&mut self, text: &[u8]) -> &mut Self {
        self.put_doubled(text, b'\'')
    }

    /// `Query_formatter % value`: puts a value in place of the first `?` that is one, with quotes if it is a text.
    pub fn format(&mut self, value: &FormatValue<'_>) -> Result {
        let mut tags = SqlSearchTags::new(self.no_backslash_escapes);
        let Some(at) = self.text.iter().position(|c| tags.is_tag(*c)) else {
            return Err(ErrorCode::new(ER_X_CMD_NUM_ARGUMENTS, "Too many arguments"));
        };
        let value = match value {
            FormatValue::Plain(text) => text.to_vec(),
            FormatValue::Text(text) => {
                let mut quoted = vec![b'\''];
                escape_string(&mut quoted, text, self.no_backslash_escapes);
                quoted.push(b'\'');
                quoted
            }
        };
        self.text.splice(at..=at, value);
        Ok(())
    }

    /// `count_tags`
    pub fn count_tags(&self) -> usize {
        let mut tags = SqlSearchTags::new(self.no_backslash_escapes);
        self.text.iter().filter(|c| tags.is_tag(**c)).count()
    }
}

pub enum FormatValue<'a> {
    Plain(&'a [u8]),
    Text(&'a [u8]),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Block {
    None,
    Quoted(u8),
    Comment,
    /// From `#`, and from `-- `
    LineComment(usize),
}

/// `Sql_search_tags`: finds each `?` that is neither in quotes nor in a comment.
struct SqlSearchTags {
    state: Block,
    /// How much of `/*` or `*/`, of `#` and of `-- ` or a line's end has come
    matching: [usize; 3],
    is_escaped: bool,
    no_backslash_escapes: bool,
}

/// `if_matching_switch_state`: whether the last character of `text` is this one.
fn matches(c: u8, matching: &mut usize, text: &[u8]) -> bool {
    loop {
        if c == text[*matching] {
            *matching += 1;
            break;
        }
        if *matching == 0 {
            break;
        }
        *matching = 0;
    }
    let is_whole = *matching == text.len();
    if is_whole {
        *matching = 0;
    }
    is_whole
}

impl SqlSearchTags {
    fn new(no_backslash_escapes: bool) -> SqlSearchTags {
        SqlSearchTags {
            state: Block::None,
            matching: [0; 3],
            is_escaped: false,
            no_backslash_escapes,
        }
    }

    fn is_tag(&mut self, c: u8) -> bool {
        const BLOCKS: [(&[u8], &[u8]); 3] = [(b"/*", b"*/"), (b"#", b"\n"), (b"-- ", b"\n")];
        match self.state {
            Block::Quoted(quote) => {
                if quote != b'`' && !self.no_backslash_escapes {
                    if std::mem::take(&mut self.is_escaped) {
                        return false;
                    }
                    if c == b'\\' {
                        self.is_escaped = true;
                        return false;
                    }
                }
                if c == quote {
                    self.state = Block::None;
                }
                return false;
            }
            Block::Comment => {
                if matches(c, &mut self.matching[0], BLOCKS[0].1) {
                    self.state = Block::None;
                }
                return false;
            }
            Block::LineComment(which) => {
                if matches(c, &mut self.matching[which], BLOCKS[which].1) {
                    self.state = Block::None;
                }
                return false;
            }
            Block::None => {}
        }
        if matches!(c, b'\'' | b'"' | b'`') {
            self.state = Block::Quoted(c);
            self.is_escaped = false;
            return false;
        }
        for which in 0..BLOCKS.len() {
            if matches(c, &mut self.matching[which], BLOCKS[which].0) {
                self.state = match which {
                    0 => Block::Comment,
                    _ => Block::LineComment(which),
                };
                return false;
            }
        }
        c == b'?'
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_in_quotes() {
        let escaped = |text: &[u8], no_backslash| {
            let mut out = Vec::new();
            escape_string(&mut out, text, no_backslash);
            out
        };
        assert_eq!(escaped("a'b\\\0é\"".as_bytes(), false), "a\\'b\\\\\\0é\\\"".as_bytes());
        assert_eq!(escaped(b"a'b\\", true), b"a''b\\");
        // The start of a character without the rest, then a quote
        assert_eq!(escaped(b"\xC3'", false), b"\\\xC3\\'");
        assert_eq!(escaped(b"\xFF'", false), b"\xFF\\'");
    }

    /// From `unittest/gunit/xplugin/xpl/query_formatter_t.cc` the kind of cases.
    #[test]
    fn placeholders() {
        let format = |query: &str, values: &[&str]| {
            let mut builder = QueryStringBuilder::new(false);
            builder.put(query);
            for value in values {
                builder
                    .format(&FormatValue::Text(value.as_bytes()))
                    .map_err(|e| e.error)?;
            }
            Ok(String::from_utf8(builder.get().to_vec()).unwrap())
        };
        for (query, expected) in [
            ("?", "'?a'"),
            ("'?' ?", "'?' '?a'"),
            ("'\\'?' ?", "'\\'?' '?a'"),
            ("\"?\" `?` ?", "\"?\" `?` '?a'"),
            ("/*?*/ ?", "/*?*/ '?a'"),
            ("/*?**/ ?", "/*?**/ '?a'"),
            ("#?\n?", "#?\n'?a'"),
            ("-- ?\n?", "-- ?\n'?a'"),
            ("--?", "--'?a'"),
            ("1/?", "1/'?a'"),
        ] {
            assert_eq!(format(query, &["?a"]), Ok(expected.to_string()), "{query}");
        }
        assert_eq!(format("?,?", &["a?", "b"]), Ok("'a?','b'".into()));
        assert_eq!(format("'?'", &["a"]), Err(ER_X_CMD_NUM_ARGUMENTS));
    }
}
