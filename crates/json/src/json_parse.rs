// Copyright (c) 2015, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql-common/json_dom.cc (Rapid_json_handler), sql-common/json_syntax_check.cc, and the parts of RapidJSON's reader.h
// that they use.

//! Text to JSON. What counts as JSON, and what is said of what does not and where, is RapidJSON's.

use crate::{JsonDom, JsonObject, ParseError};

/// `JSON_DOCUMENT_MAX_DEPTH`
pub const JSON_DOCUMENT_MAX_DEPTH: usize = 100;

/// What takes the parts of a document as they are read; `false` ends it.
pub trait Handler {
    fn null(&mut self) -> bool;
    fn bool(&mut self, v: bool) -> bool;
    /// An integer: what fits into 32 bits is never unsigned.
    fn int(&mut self, v: i64) -> bool;
    fn uint(&mut self, v: u64) -> bool;
    fn double(&mut self, v: f64) -> bool;
    fn string(&mut self, v: &[u8]) -> bool;
    fn start_object(&mut self) -> bool;
    fn key(&mut self, v: &[u8]) -> bool;
    fn end_object(&mut self, members: usize) -> bool;
    fn start_array(&mut self) -> bool;
    fn end_array(&mut self, elements: usize) -> bool;
    /// The document was refused for its depth.
    fn too_deep(&self) -> bool {
        false
    }
}

struct Reader<'t, H> {
    text: &'t [u8],
    pos: usize,
    handler: H,
    /// A string with escapes, without them.
    unescaped: Vec<u8>,
}

type Parsed = Result<(), (&'static str, usize)>;

const TERMINATION: &str = "Terminate parsing due to Handler error.";
const INVALID_VALUE: &str = "Invalid value.";
const TOO_BIG: &str = "Number too big to be stored in double.";

impl<H: Handler> Reader<'_, H> {
    /// A NUL byte is the end.
    #[inline]
    fn peek(&self) -> u8 {
        self.text.get(self.pos).copied().unwrap_or(0)
    }

    #[inline]
    fn consume(&mut self, c: u8) -> bool {
        let found = self.peek() == c;
        self.pos += found as usize;
        found
    }

    #[inline]
    fn skip_whitespace(&mut self) {
        while matches!(self.peek(), b' ' | b'\n' | b'\r' | b'\t') {
            self.pos += 1;
        }
    }

    fn told(&self, go_on: bool, offset: usize) -> Parsed {
        if go_on { Ok(()) } else { Err((TERMINATION, offset)) }
    }

    fn document(&mut self) -> Parsed {
        self.skip_whitespace();
        if self.peek() == 0 {
            return Err(("The document is empty.", self.pos));
        }
        self.value()?;
        self.skip_whitespace();
        if self.peek() != 0 {
            return Err(("The document root must not be followed by other values.", self.pos));
        }
        Ok(())
    }

    fn value(&mut self) -> Parsed {
        let go_on = match self.peek() {
            b'n' => {
                self.word(b"null")?;
                self.handler.null()
            }
            b't' => {
                self.word(b"true")?;
                self.handler.bool(true)
            }
            b'f' => {
                self.word(b"false")?;
                self.handler.bool(false)
            }
            b'"' => return self.string(false),
            b'{' => return self.object(),
            b'[' => return self.array(),
            _ => return self.number(),
        };
        self.told(go_on, self.pos)
    }

    fn word(&mut self, word: &[u8]) -> Parsed {
        for &c in word {
            if !self.consume(c) {
                return Err((INVALID_VALUE, self.pos));
            }
        }
        Ok(())
    }

    fn object(&mut self) -> Parsed {
        self.pos += 1;
        let go_on = self.handler.start_object();
        self.told(go_on, self.pos)?;
        self.skip_whitespace();
        let mut members = 0;
        while members > 0 || !self.consume(b'}') {
            if self.peek() != b'"' {
                return Err(("Missing a name for object member.", self.pos));
            }
            self.string(true)?;
            self.skip_whitespace();
            if !self.consume(b':') {
                return Err(("Missing a colon after a name of object member.", self.pos));
            }
            self.skip_whitespace();
            self.value()?;
            self.skip_whitespace();
            members += 1;
            if self.consume(b'}') {
                break;
            }
            if !self.consume(b',') {
                return Err(("Missing a comma or '}' after an object member.", self.pos));
            }
            self.skip_whitespace();
        }
        let go_on = self.handler.end_object(members);
        self.told(go_on, self.pos)
    }

    fn array(&mut self) -> Parsed {
        self.pos += 1;
        let go_on = self.handler.start_array();
        self.told(go_on, self.pos)?;
        self.skip_whitespace();
        let mut elements = 0;
        while elements > 0 || !self.consume(b']') {
            self.value()?;
            elements += 1;
            self.skip_whitespace();
            if self.consume(b',') {
                self.skip_whitespace();
            } else if self.consume(b']') {
                break;
            } else {
                return Err(("Missing a comma or ']' after an array element.", self.pos));
            }
        }
        let go_on = self.handler.end_array(elements);
        self.told(go_on, self.pos)
    }

    fn string(&mut self, is_key: bool) -> Parsed {
        self.pos += 1;
        self.unescaped.clear();
        let mut plain = self.pos;
        let end = loop {
            match self.peek() {
                b'"' => break self.pos,
                b'\\' => {
                    self.unescaped.extend(&self.text[plain..self.pos]);
                    self.escape()?;
                    plain = self.pos;
                }
                0 => return Err(("Missing a closing quotation mark in string.", self.pos)),
                1..0x20 => return Err(("Invalid encoding in string.", self.pos)),
                _ => self.pos += 1,
            }
        };
        self.pos += 1;
        let text = if self.unescaped.is_empty() {
            &self.text[plain..end]
        } else {
            self.unescaped.extend(&self.text[plain..end]);
            &self.unescaped
        };
        let go_on = if is_key {
            self.handler.key(text)
        } else {
            self.handler.string(text)
        };
        self.told(go_on, self.pos)
    }

    fn escape(&mut self) -> Parsed {
        const BAD_PAIR: &str = "The surrogate pair in string is invalid.";
        let start = self.pos;
        self.pos += 1;
        let c = match self.peek() {
            c @ (b'"' | b'/' | b'\\') => c,
            b'b' => 8,
            b'f' => 12,
            b'n' => b'\n',
            b'r' => b'\r',
            b't' => b'\t',
            b'u' => {
                self.pos += 1;
                let mut codepoint = self.hex4(start)?;
                if (0xDC00..0xE000).contains(&codepoint) {
                    return Err((BAD_PAIR, start));
                }
                if (0xD800..0xDC00).contains(&codepoint) {
                    if !self.consume(b'\\') || !self.consume(b'u') {
                        return Err((BAD_PAIR, start));
                    }
                    let low = self.hex4(start)?;
                    if !(0xDC00..0xE000).contains(&low) {
                        return Err((BAD_PAIR, start));
                    }
                    codepoint = ((codepoint - 0xD800) << 10 | (low - 0xDC00)) + 0x10000;
                }
                let c = char::from_u32(codepoint).expect("surrogates are paired");
                self.unescaped.extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes());
                return Ok(());
            }
            _ => return Err(("Invalid escape character in string.", start)),
        };
        self.pos += 1;
        self.unescaped.push(c);
        Ok(())
    }

    fn hex4(&mut self, start: usize) -> Result<u32, (&'static str, usize)> {
        let mut codepoint = 0;
        for _ in 0..4 {
            let digit = (self.peek() as char).to_digit(16);
            codepoint = codepoint << 4 | digit.ok_or(("Incorrect hex digit after \\u escape in string.", start))?;
            self.pos += 1;
        }
        Ok(codepoint)
    }

    fn digits(&mut self) -> bool {
        let start = self.pos;
        while self.peek().is_ascii_digit() {
            self.pos += 1;
        }
        self.pos > start
    }

    fn number(&mut self) -> Parsed {
        let start = self.pos;
        let minus = self.consume(b'-');
        let first = self.pos;
        // Nothing but a point or an exponent goes on after a zero.
        if !self.consume(b'0') && !self.digits() {
            return Err((INVALID_VALUE, self.pos));
        }
        let integer = &self.text[first..self.pos];
        let mut is_double = false;
        let mut fraction_digits = 0;
        if self.consume(b'.') {
            is_double = true;
            let point = self.pos;
            if !self.digits() {
                return Err(("Miss fraction part in number.", self.pos));
            }
            fraction_digits = self.pos - point;
        }
        if self.consume(b'e') || self.consume(b'E') {
            is_double = true;
            let exponent_minus = !self.consume(b'+') && self.consume(b'-');
            let exponent = self.pos;
            if !self.digits() {
                return Err(("Miss exponent in number.", self.pos));
            }
            // A big exponent is refused even where the digits are all zero, one that the fraction makes up for is not. The fraction
            // counts with as many digits as the reader takes into its number, which are 17 significant ones.
            let digits = &self.text[exponent..self.pos];
            if !exponent_minus && digits.len() > 1 {
                let value = digits
                    .iter()
                    .fold(0u64, |v, d| (v * 10 + u64::from(d - b'0')).min(1 << 40));
                if value > 308 + self.counted_fraction(integer, first, fraction_digits) as u64 {
                    return Err((TOO_BIG, start));
                }
            }
        }
        if !is_double {
            let value = integer
                .iter()
                .try_fold(0u64, |v, d| v.checked_mul(10)?.checked_add(u64::from(d - b'0')));
            let go_on = match value {
                Some(v) if minus && v <= 1 << 63 => Some(self.handler.int((v as i64).wrapping_neg())),
                Some(v) if !minus && v <= u32::MAX.into() => Some(self.handler.int(v as i64)),
                Some(v) if !minus => Some(self.handler.uint(v)),
                _ => None,
            };
            if let Some(go_on) = go_on {
                return self.told(go_on, start);
            }
        }
        let text = std::str::from_utf8(&self.text[start..self.pos]).expect("it is ASCII");
        let value: f64 = text.parse().expect("it has the form of a number");
        if value.is_infinite() {
            return Err((TOO_BIG, start));
        }
        let go_on = self.handler.double(value);
        self.told(go_on, start)
    }

    /// `-expFrac`: how many digits after the point RapidJSON reckons with.
    fn counted_fraction(&self, integer: &[u8], first: usize, fraction_digits: usize) -> usize {
        let start = first + integer.len() + 1;
        let parsed = integer
            .iter()
            .try_fold(0u64, |v, d| v.checked_mul(10)?.checked_add(u64::from(d - b'0')));
        let Some(mut value) = parsed else {
            return 0;
        };
        let mut significant = integer.len() - 1;
        let mut counted = 0;
        let mut exact = true;
        for d in &self.text[start.min(self.text.len())..][..fraction_digits] {
            exact = exact && value < 1 << 53;
            if exact {
                value = value * 10 + u64::from(d - b'0');
            } else if significant >= 17 {
                break;
            }
            counted += 1;
            significant += (value != 0) as usize;
        }
        counted
    }
}

/// Reads a document and gives its parts to `handler`, which comes back.
pub fn read<H: Handler>(text: &[u8], handler: H) -> (H, Result<(), ParseError>) {
    let mut reader = Reader {
        text,
        pos: 0,
        handler,
        unescaped: Vec::new(),
    };
    let result = reader.document().map_err(|(message, offset)| ParseError {
        message,
        offset,
        too_deep: reader.handler.too_deep(),
    });
    (reader.handler, result)
}

/// `Rapid_json_handler`: builds the tree. A container lies on the stack until it ends.
#[derive(Default)]
struct DomBuilder {
    done: Option<JsonDom>,
    open: Vec<(JsonDom, Vec<u8>)>,
    too_deep: bool,
}

impl DomBuilder {
    fn seeing_value(&mut self, value: JsonDom) -> bool {
        match self.open.last_mut() {
            None => self.done = Some(value),
            Some((JsonDom::Array(array), _)) => array.push(value),
            Some((JsonDom::Object(object), key)) => object.add(std::mem::take(key), value),
            Some(_) => unreachable!("only containers are open"),
        }
        true
    }

    fn start(&mut self, value: JsonDom) -> bool {
        self.open.push((value, Vec::new()));
        self.too_deep = self.open.len() > JSON_DOCUMENT_MAX_DEPTH;
        !self.too_deep
    }

    fn end(&mut self) -> bool {
        let (value, _) = self.open.pop().expect("it was started");
        self.seeing_value(value)
    }
}

impl Handler for DomBuilder {
    fn null(&mut self) -> bool {
        self.seeing_value(JsonDom::Null)
    }
    fn bool(&mut self, v: bool) -> bool {
        self.seeing_value(JsonDom::Boolean(v))
    }
    fn int(&mut self, v: i64) -> bool {
        self.seeing_value(JsonDom::Int(v))
    }
    fn uint(&mut self, v: u64) -> bool {
        self.seeing_value(JsonDom::Uint(v))
    }
    fn double(&mut self, v: f64) -> bool {
        self.seeing_value(JsonDom::Double(v))
    }
    fn string(&mut self, v: &[u8]) -> bool {
        self.seeing_value(JsonDom::String(v.into()))
    }
    fn start_object(&mut self) -> bool {
        self.start(JsonDom::Object(JsonObject::default()))
    }
    fn key(&mut self, v: &[u8]) -> bool {
        let (_, key) = self.open.last_mut().expect("a key stands in an object");
        *key = v.into();
        true
    }
    fn end_object(&mut self, _: usize) -> bool {
        self.end()
    }
    fn start_array(&mut self) -> bool {
        self.start(JsonDom::Array(Vec::new()))
    }
    fn end_array(&mut self, _: usize) -> bool {
        self.end()
    }
    fn too_deep(&self) -> bool {
        self.too_deep
    }
}

/// `Json_dom::parse(const char *, …)`: a text in utf8mb4.
pub fn parse(text: &[u8]) -> Result<JsonDom, ParseError> {
    let (builder, result) = read(text, DomBuilder::default());
    result?;
    Ok(builder.done.expect("a document has a value"))
}

/// `Syntax_check_handler`
#[derive(Default)]
pub(crate) struct SyntaxCheck {
    depth: usize,
    pub(crate) too_deep: bool,
}

impl SyntaxCheck {
    fn start(&mut self) -> bool {
        self.depth += 1;
        self.too_deep = self.depth > JSON_DOCUMENT_MAX_DEPTH;
        !self.too_deep
    }

    fn end(&mut self) -> bool {
        self.depth -= 1;
        true
    }
}

impl Handler for SyntaxCheck {
    fn null(&mut self) -> bool {
        true
    }
    fn bool(&mut self, _: bool) -> bool {
        true
    }
    fn int(&mut self, _: i64) -> bool {
        true
    }
    fn uint(&mut self, _: u64) -> bool {
        true
    }
    fn double(&mut self, _: f64) -> bool {
        true
    }
    fn string(&mut self, _: &[u8]) -> bool {
        true
    }
    fn start_object(&mut self) -> bool {
        self.start()
    }
    fn key(&mut self, _: &[u8]) -> bool {
        true
    }
    fn end_object(&mut self, _: usize) -> bool {
        self.end()
    }
    fn start_array(&mut self) -> bool {
        self.start()
    }
    fn end_array(&mut self, _: usize) -> bool {
        self.end()
    }
    fn too_deep(&self) -> bool {
        self.too_deep
    }
}

/// `is_valid_json_syntax`
pub fn is_valid_json_syntax(text: &[u8]) -> Result<(), ParseError> {
    read(text, SyntaxCheck::default()).1
}
