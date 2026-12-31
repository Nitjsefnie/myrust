// Copyright (c) 2015, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql-common/json_syntax_check.cc and the reader of RapidJSON that it uses.

//! Whether a text is JSON, with RapidJSON's words and place of an error. Attributes of tables, columns and users are JSON,
//! and the grammar refuses them if they are not.

/// `JSON_DOCUMENT_MAX_DEPTH`
const JSON_DOCUMENT_MAX_DEPTH: usize = 100;

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum JsonError {
    /// What is wrong, and at which byte.
    Syntax(&'static str, usize),
    /// `ER_JSON_DOCUMENT_TOO_DEEP`
    TooDeep,
}

struct Reader<'a> {
    text: &'a [u8],
    at: usize,
}

/// `is_valid_json_syntax`
pub(crate) fn check_json_syntax(text: &[u8]) -> Result<(), JsonError> {
    let mut r = Reader { text, at: 0 };
    r.skip_whitespace();
    if r.peek() == 0 {
        return r.error("The document is empty.");
    }
    r.value(0)?;
    r.skip_whitespace();
    match r.peek() {
        0 => Ok(()),
        _ => r.error("The document root must not be followed by other values."),
    }
}

impl Reader<'_> {
    fn error(&self, what: &'static str) -> Result<(), JsonError> {
        Err(JsonError::Syntax(what, self.at))
    }

    /// The next byte, 0 at the end.
    fn peek(&self) -> u8 {
        self.text.get(self.at).copied().unwrap_or(0)
    }

    fn consume(&mut self, c: u8) -> bool {
        let found = self.at < self.text.len() && self.text[self.at] == c;
        self.at += found as usize;
        found
    }

    fn skip_whitespace(&mut self) {
        while matches!(self.peek(), b' ' | b'\n' | b'\r' | b'\t') {
            self.at += 1;
        }
    }

    fn digits(&mut self) -> usize {
        let from = self.at;
        while self.peek().is_ascii_digit() {
            self.at += 1;
        }
        self.at - from
    }

    fn value(&mut self, depth: usize) -> Result<(), JsonError> {
        match self.peek() {
            b'n' => self.word(b"null"),
            b't' => self.word(b"true"),
            b'f' => self.word(b"false"),
            b'"' => self.string(),
            b'{' => self.object(depth + 1),
            b'[' => self.array(depth + 1),
            _ => self.number(),
        }
    }

    fn word(&mut self, word: &[u8]) -> Result<(), JsonError> {
        match word.iter().all(|&c| self.consume(c)) {
            true => Ok(()),
            false => self.error("Invalid value."),
        }
    }

    fn object(&mut self, depth: usize) -> Result<(), JsonError> {
        self.at += 1;
        if depth > JSON_DOCUMENT_MAX_DEPTH {
            return Err(JsonError::TooDeep);
        }
        self.skip_whitespace();
        if self.consume(b'}') {
            return Ok(());
        }
        loop {
            if self.peek() != b'"' {
                return self.error("Missing a name for object member.");
            }
            self.string()?;
            self.skip_whitespace();
            if !self.consume(b':') {
                return self.error("Missing a colon after a name of object member.");
            }
            self.skip_whitespace();
            self.value(depth)?;
            self.skip_whitespace();
            if self.consume(b'}') {
                return Ok(());
            }
            if !self.consume(b',') {
                return self.error("Missing a comma or '}' after an object member.");
            }
            self.skip_whitespace();
        }
    }

    fn array(&mut self, depth: usize) -> Result<(), JsonError> {
        self.at += 1;
        if depth > JSON_DOCUMENT_MAX_DEPTH {
            return Err(JsonError::TooDeep);
        }
        self.skip_whitespace();
        if self.consume(b']') {
            return Ok(());
        }
        loop {
            self.value(depth)?;
            self.skip_whitespace();
            if self.consume(b']') {
                return Ok(());
            }
            if !self.consume(b',') {
                return self.error("Missing a comma or ']' after an array element.");
            }
            self.skip_whitespace();
        }
    }

    fn string(&mut self) -> Result<(), JsonError> {
        self.at += 1;
        loop {
            match self.peek() {
                b'\\' => {
                    let escape = self.at;
                    self.at += 1;
                    match self.peek() {
                        b'"' | b'/' | b'\\' | b'b' | b'f' | b'n' | b'r' | b't' => self.at += 1,
                        b'u' => {
                            self.at += 1;
                            self.unicode(escape)?;
                        }
                        _ => return Err(JsonError::Syntax("Invalid escape character in string.", escape)),
                    }
                }
                b'"' => {
                    self.at += 1;
                    return Ok(());
                }
                0 => return self.error("Missing a closing quotation mark in string."),
                1..=0x1f => return self.error("Invalid encoding in string."),
                _ => self.at += 1,
            }
        }
    }

    /// The rest of `\uXXXX`, and a second one if this is the first half of a surrogate pair.
    fn unicode(&mut self, escape: usize) -> Result<(), JsonError> {
        let no_pair = Err(JsonError::Syntax("The surrogate pair in string is invalid.", escape));
        match self.hex4(escape)? {
            0xd800..=0xdbff => {
                if !(self.consume(b'\\') && self.consume(b'u')) {
                    return no_pair;
                }
                match self.hex4(escape)? {
                    0xdc00..=0xdfff => Ok(()),
                    _ => no_pair,
                }
            }
            0xdc00..=0xdfff => no_pair,
            _ => Ok(()),
        }
    }

    fn hex4(&mut self, escape: usize) -> Result<u32, JsonError> {
        let mut code = 0;
        for _ in 0..4 {
            let Some(digit) = (self.peek() as char).to_digit(16) else {
                return Err(JsonError::Syntax(
                    "Incorrect hex digit after \\u escape in string.",
                    escape,
                ));
            };
            code = code << 4 | digit;
            self.at += 1;
        }
        Ok(code)
    }

    fn number(&mut self) -> Result<(), JsonError> {
        let start = self.at;
        self.consume(b'-');
        if !self.consume(b'0') && self.digits() == 0 {
            return self.error("Invalid value.");
        }
        if self.consume(b'.') && self.digits() == 0 {
            return self.error("Miss fraction part in number.");
        }
        if self.consume(b'e') || self.consume(b'E') {
            let _ = self.consume(b'+') || self.consume(b'-');
            if self.digits() == 0 {
                return self.error("Miss exponent in number.");
            }
        }
        let number = std::str::from_utf8(&self.text[start..self.at]).unwrap();
        match number.parse::<f64>().unwrap().is_finite() {
            true => Ok(()),
            false => Err(JsonError::Syntax("Number too big to be stored in double.", start)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The answers are those of `CREATE TABLE t (a INT) ENGINE_ATTRIBUTE='...'` of MySQL.
    #[test]
    fn errors_are_rapidjsons() {
        for (text, what, at) in [
            ("{\"a\":[1,-2.5e-3,null,true,\"\\u00e4\\ud83d\\ude00\"]} ", "", 0),
            ("  ", "The document is empty.", 2),
            ("{} 1", "The document root must not be followed by other values.", 3),
            ("{a:1}", "Missing a name for object member.", 1),
            ("{\"a\" 1}", "Missing a colon after a name of object member.", 5),
            ("{\"a\":1 2}", "Missing a comma or '}' after an object member.", 7),
            ("[1 2]", "Missing a comma or ']' after an array element.", 3),
            ("[nul]", "Invalid value.", 4),
            ("[1,]", "Invalid value.", 3),
            ("[-]", "Invalid value.", 2),
            ("[1.]", "Miss fraction part in number.", 3),
            ("[1e+]", "Miss exponent in number.", 4),
            ("[1e999]", "Number too big to be stored in double.", 1),
            ("[\"abc", "Missing a closing quotation mark in string.", 5),
            ("[\"\\q\"]", "Invalid escape character in string.", 2),
            ("[\"\\u00g0\"]", "Incorrect hex digit after \\u escape in string.", 2),
            ("[\"\\ud83d\"]", "The surrogate pair in string is invalid.", 2),
        ] {
            let expected = match what {
                "" => Ok(()),
                _ => Err(JsonError::Syntax(what, at)),
            };
            assert_eq!(check_json_syntax(text.as_bytes()), expected, "{text}");
        }
        assert_eq!(check_json_syntax(&[b'['; 101]), Err(JsonError::TooDeep));
    }
}
