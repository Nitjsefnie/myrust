// Copyright (c) 2024, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, libs/mysql/gtids/strconv/gtid_text_format_conv.h, libs/mysql/sets/strconv/decode.h,
// libs/mysql/strconv/conv/text_parser.h.

//! The reader of `GTID_SUBSET` and `GTID_SUBTRACT`, which is not that of the variables: it takes other texts, and says where it stopped and why.

use crate::gtid::{GNO_END, GtidSet, Interval, Tsid, Uuid};
use std::fmt::Write;

enum Message {
    Sentence(&'static str),
    Expected(&'static str),
}

struct Parser<'a> {
    text: &'a [u8],
    pos: usize,
    /// The error furthest in the text, also of what was tried and given up
    error: Option<(usize, Message)>,
}

/// What was tried does not stand there.
struct No;

impl Parser<'_> {
    fn rest(&self) -> &[u8] {
        &self.text[self.pos..]
    }

    fn fail<T>(&mut self, message: Message, pos: usize) -> Result<T, No> {
        if self.error.as_ref().is_none_or(|e| pos >= e.0) {
            self.error = Some((pos, message));
        }
        Err(No)
    }

    fn skip_whitespace(&mut self) {
        let blank = |c: &&u8| c.is_ascii_whitespace() || **c == 0x0B;
        self.pos += self.rest().iter().take_while(blank).count();
    }

    fn literal(&mut self, c: u8, name: &'static str) -> Result<(), No> {
        let before = self.pos;
        self.skip_whitespace();
        if self.rest().first() != Some(&c) {
            self.pos = before;
            return self.fail(Message::Expected(name), before);
        }
        self.pos += 1;
        self.skip_whitespace();
        Ok(())
    }

    fn hex_byte(&mut self) -> Result<u8, No> {
        if self.rest().len() < 2 {
            return self.fail(Message::Sentence("Expected at least two hex digits"), self.pos);
        }
        let mut byte = 0;
        for _ in 0..2 {
            let Some(digit) = (self.text[self.pos] as char).to_digit(16) else {
                return self.fail(Message::Sentence("Expected hex digit"), self.pos);
            };
            byte = byte << 4 | digit as u8;
            self.pos += 1;
        }
        Ok(byte)
    }

    fn character(&mut self, c: u8, name: &'static str) -> Result<(), No> {
        if self.rest().first() != Some(&c) {
            return self.fail(Message::Expected(name), self.pos);
        }
        self.pos += 1;
        Ok(())
    }

    /// With or without the hyphens, and in braces
    fn uuid(&mut self) -> Result<Uuid, No> {
        self.skip_whitespace();
        let braces = self.rest().first() == Some(&b'{');
        self.pos += usize::from(braces);
        let mut uuid = Uuid::default();
        let mut hyphens = false;
        for i in 0..uuid.0.len() {
            if i == 4 {
                hyphens = self.rest().first() == Some(&b'-');
            }
            if hyphens && matches!(i, 4 | 6 | 8 | 10) {
                self.character(b'-', "-")?;
            }
            uuid.0[i] = self.hex_byte()?;
        }
        if braces {
            self.character(b'}', "}")?;
        }
        self.skip_whitespace();
        Ok(uuid)
    }

    fn tag(&mut self) -> Result<String, No> {
        let good = |(i, c): &(usize, &u8)| c.is_ascii_alphabetic() || **c == b'_' || *i > 0 && c.is_ascii_digit();
        let len = self.rest().iter().enumerate().take_while(good).count();
        if !(1..=32).contains(&len) {
            return self.fail(Message::Sentence("Invalid tag format"), self.pos);
        }
        let tag = self.rest()[..len].iter().map(|c| c.to_ascii_lowercase() as char);
        let tag = tag.collect();
        self.pos += len;
        self.skip_whitespace();
        Ok(tag)
    }

    fn number(&mut self) -> Result<i64, No> {
        let rest = self.rest();
        let sign = usize::from(rest.first() == Some(&b'-'));
        let digits = rest[sign..].iter().take_while(|c| c.is_ascii_digit()).count();
        if digits == 0 {
            return self.fail(Message::Sentence("Expected number"), self.pos);
        }
        let len = sign + digits;
        match std::str::from_utf8(&rest[..len]).ok().and_then(|t| t.parse().ok()) {
            Some(n) => {
                self.pos += len;
                self.skip_whitespace();
                Ok(n)
            }
            None => self.fail(Message::Sentence("Number out of range"), self.pos),
        }
    }

    fn interval(&mut self) -> Result<Interval, No> {
        let before = self.pos;
        let start = self.number()?;
        if !(1..GNO_END).contains(&start) {
            return self.fail(Message::Sentence("Interval start out of range"), before);
        }
        let back = self.pos;
        let mut last = || {
            self.literal(b'-', "-")?;
            let last = self.number()?;
            match (0..GNO_END).contains(&last) {
                true => Ok(last),
                false => self.fail(Message::Sentence("Interval end out of range"), self.pos),
            }
        };
        let last = last().unwrap_or_else(|No| {
            self.pos = back;
            start
        });
        Ok(Interval { start, end: last + 1 })
    }

    fn colon(&mut self) -> Result<(), No> {
        self.literal(b':', ":")
    }

    /// Tries it, and goes back when it is not there.
    fn optional<T>(&mut self, read: impl FnOnce(&mut Self) -> Result<T, No>) -> Option<T> {
        let before = self.pos;
        let found = read(self);
        if found.is_err() {
            self.pos = before;
        }
        found.ok()
    }

    /// The tags and intervals of one server
    fn element(&mut self, set: &mut GtidSet) -> Result<(), No> {
        let mut tsid = Tsid {
            uuid: self.uuid()?,
            tag: String::new(),
        };
        loop {
            let before = self.pos;
            while let Some(tag) = self.optional(|p| p.colon().and_then(|()| p.tag())) {
                tsid.tag = tag;
            }
            while let Some(iv) = self.optional(|p| p.colon().and_then(|()| p.interval())) {
                set.add_interval(&tsid, iv);
            }
            if self.pos == before {
                return Ok(());
            }
        }
    }

    /// The text of the error, as `encode_impl` of a `Parser`
    fn error_text(&self) -> String {
        const MAX: usize = 48;
        const HERE: &str = "[HERE]";
        const MAX_PREFIX: usize = (MAX - HERE.len()) / 3;
        const MAX_SUFFIX: usize = MAX - MAX_PREFIX - HERE.len();
        let (pos, mut text) = match &self.error {
            Some((pos, message)) if *pos >= self.pos => (
                *pos,
                match message {
                    Message::Sentence(s) => s.to_string(),
                    Message::Expected(s) => format!("Expected \"{s}\""),
                },
            ),
            _ => (self.pos, "Expected end of string".to_string()),
        };
        let (before, after) = self.text.split_at(pos);
        if pos == 0 {
            text += " at the beginning of the string: \"";
        } else {
            let _ = write!(text, " after {pos} characters, marked by {HERE} in: \"");
            if pos > MAX_PREFIX {
                text += "...";
                escape(&mut text, &before[pos - (MAX_PREFIX - 3)..]);
            } else {
                escape(&mut text, before);
            }
            text += HERE;
        }
        if after.len() > MAX_SUFFIX {
            escape(&mut text, &after[..MAX_SUFFIX - 3]);
            text += "...";
        } else {
            escape(&mut text, after);
        }
        text + "\""
    }
}

/// `Escaped_format`
fn escape(out: &mut String, text: &[u8]) {
    for &c in text {
        match c {
            b'\t' => out.push_str("\\t"),
            b'\n' => out.push_str("\\n"),
            b'\r' => out.push_str("\\r"),
            b'"' | b'\\' => out.extend(['\\', c as char]),
            b' '..=b'~' => out.push(c as char),
            _ => drop(write!(out, "\\x{c:02x}")),
        }
    }
}

/// `gtid_set_decode_text_report_errors`: what `ER_MALFORMED_GTID_SET_SPECIFICATION` shows, if the text is none.
pub fn decode_gtid_set(text: &[u8]) -> Result<GtidSet, Vec<u8>> {
    let mut p = Parser {
        text,
        pos: 0,
        error: None,
    };
    let mut set = GtidSet::default();
    p.skip_whitespace();
    while p.literal(b',', ",").is_ok() {}
    while p.optional(|p| p.element(&mut set)).is_some() {
        if p.literal(b',', ",").is_err() {
            break;
        }
        while p.literal(b',', ",").is_ok() {}
    }
    if p.pos == text.len() {
        return Ok(set);
    }
    let message = p.error_text().into_bytes();
    const MAX_LENGTH: usize = 200;
    Err(match message.len() <= MAX_LENGTH {
        true => message,
        false => text[..text.len().min(MAX_LENGTH)].to_vec(),
    })
}
