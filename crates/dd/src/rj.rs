// Copyright (c) 2017, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/dd/impl/sdi_impl.h and the parts of RapidJSON that it uses.

//! JSON as the dictionary writes it: no spaces, keys in the order of the program, integers and texts only.

/// `Sdi_writer`
#[derive(Default)]
pub struct Writer {
    out: Vec<u8>,
    comma: bool,
}

impl Writer {
    pub fn into_bytes(self) -> Vec<u8> {
        self.out
    }

    fn separate(&mut self) {
        if self.comma {
            self.out.push(b',');
        }
        self.comma = true;
    }

    fn open(&mut self, c: u8) {
        self.separate();
        self.out.push(c);
        self.comma = false;
    }

    fn close(&mut self, c: u8) {
        self.out.push(c);
        self.comma = true;
    }

    pub fn start_object(&mut self) {
        self.open(b'{');
    }

    pub fn end_object(&mut self) {
        self.close(b'}');
    }

    pub fn start_array(&mut self) {
        self.open(b'[');
    }

    pub fn end_array(&mut self) {
        self.close(b']');
    }

    pub fn key(&mut self, key: &str) {
        self.string(key.as_bytes());
        self.out.push(b':');
        self.comma = false;
    }

    /// A value that is JSON already.
    pub fn raw(&mut self, json: &[u8]) {
        self.separate();
        self.out.extend_from_slice(json);
    }

    pub fn bool(&mut self, v: bool) {
        self.separate();
        self.out.extend_from_slice(if v { b"true" } else { b"false" });
    }

    pub fn uint(&mut self, v: u64) {
        self.separate();
        self.out.extend_from_slice(v.to_string().as_bytes());
    }

    pub fn int(&mut self, v: i64) {
        self.separate();
        self.out.extend_from_slice(v.to_string().as_bytes());
    }

    pub fn string(&mut self, text: &[u8]) {
        self.separate();
        self.out.push(b'"');
        for &c in text {
            let short = match c {
                b'"' | b'\\' => c,
                0x08 => b'b',
                0x0C => b'f',
                b'\n' => b'n',
                b'\r' => b'r',
                b'\t' => b't',
                0..=0x1F => {
                    self.out.extend_from_slice(format!("\\u{c:04X}").as_bytes());
                    continue;
                }
                _ => {
                    self.out.push(c);
                    continue;
                }
            };
            self.out.extend_from_slice(&[b'\\', short]);
        }
        self.out.push(b'"');
    }
}

/// `RJ_Value`
#[derive(Clone, Debug, PartialEq)]
pub enum Json {
    Null,
    Bool(bool),
    Uint(u64),
    Int(i64),
    /// A number that is no integer, which the dictionary never writes.
    Real(f64),
    String(Vec<u8>),
    Array(Vec<Json>),
    Object(Vec<(Vec<u8>, Json)>),
}

impl Json {
    pub fn get(&self, key: &str) -> Option<&Json> {
        match self {
            Json::Object(members) => members.iter().find(|m| m.0 == key.as_bytes()).map(|m| &m.1),
            _ => None,
        }
    }

    pub fn as_u64(&self) -> Option<u64> {
        match self {
            Json::Uint(v) => Some(*v),
            _ => None,
        }
    }

    pub fn as_bytes(&self) -> Option<&[u8]> {
        match self {
            Json::String(s) => Some(s),
            _ => None,
        }
    }

    /// `Json_wrapper::to_string`: as the server writes a value of type JSON, with spaces, and shorter keys first.
    pub fn to_text(&self) -> Vec<u8> {
        let mut out = Vec::new();
        self.append(&mut out);
        out
    }

    fn append(&self, out: &mut Vec<u8>) {
        let scalar = |out: &mut Vec<u8>, write: &dyn Fn(&mut Writer)| {
            let mut writer = Writer::default();
            write(&mut writer);
            out.extend(writer.into_bytes());
        };
        match self {
            Json::Null => scalar(out, &|w| w.raw(b"null")),
            Json::Bool(v) => scalar(out, &|w| w.bool(*v)),
            Json::Uint(v) => scalar(out, &|w| w.uint(*v)),
            Json::Int(v) => scalar(out, &|w| w.int(*v)),
            Json::Real(v) => scalar(out, &|w| w.raw(format!("{v:?}").as_bytes())),
            Json::String(v) => scalar(out, &|w| w.string(v)),
            Json::Array(values) => {
                out.push(b'[');
                for (i, value) in values.iter().enumerate() {
                    out.extend_from_slice(if i > 0 { b", " } else { b"" });
                    value.append(out);
                }
                out.push(b']');
            }
            Json::Object(members) => {
                let mut members: Vec<_> = members.iter().collect();
                members.sort_by(|a, b| (a.0.len(), &a.0).cmp(&(b.0.len(), &b.0)));
                out.push(b'{');
                for (i, (key, value)) in members.into_iter().enumerate() {
                    out.extend_from_slice(if i > 0 { b", " } else { b"" });
                    scalar(out, &|w| w.string(key));
                    out.extend_from_slice(b": ");
                    value.append(out);
                }
                out.push(b'}');
            }
        }
    }

    /// `None` for what is no JSON.
    pub fn parse(text: &[u8]) -> Option<Json> {
        let mut p = Parser { text, at: 0 };
        let value = p.value(0)?;
        p.skip_spaces();
        (p.at == text.len()).then_some(value)
    }
}

/// No object of the dictionary is as deep as this.
const MAX_DEPTH: u32 = 100;

struct Parser<'a> {
    text: &'a [u8],
    at: usize,
}

impl Parser<'_> {
    fn skip_spaces(&mut self) {
        while matches!(self.text.get(self.at), Some(b' ' | b'\n' | b'\r' | b'\t')) {
            self.at += 1;
        }
    }

    fn next(&mut self) -> Option<u8> {
        self.at += 1;
        self.text.get(self.at - 1).copied()
    }

    fn take(&mut self, word: &[u8]) -> Option<()> {
        let there = self.text[self.at..].starts_with(word);
        self.at += word.len();
        there.then_some(())
    }

    fn value(&mut self, depth: u32) -> Option<Json> {
        if depth > MAX_DEPTH {
            return None;
        }
        self.skip_spaces();
        match self.text.get(self.at)? {
            b'n' => self.take(b"null").map(|()| Json::Null),
            b't' => self.take(b"true").map(|()| Json::Bool(true)),
            b'f' => self.take(b"false").map(|()| Json::Bool(false)),
            b'"' => self.string().map(Json::String),
            b'[' => {
                let mut items = Vec::new();
                self.list(b']', |p| {
                    items.push(p.value(depth + 1)?);
                    Some(())
                })?;
                Some(Json::Array(items))
            }
            b'{' => {
                let mut members = Vec::new();
                self.list(b'}', |p| {
                    let key = p.string()?;
                    p.skip_spaces();
                    p.take(b":")?;
                    members.push((key, p.value(depth + 1)?));
                    Some(())
                })?;
                Some(Json::Object(members))
            }
            _ => self.number(),
        }
    }

    /// What stands between a bracket and its end, with commas between.
    fn list(&mut self, end: u8, mut item: impl FnMut(&mut Self) -> Option<()>) -> Option<()> {
        self.at += 1;
        self.skip_spaces();
        if self.text.get(self.at) == Some(&end) {
            self.at += 1;
            return Some(());
        }
        loop {
            self.skip_spaces();
            item(self)?;
            self.skip_spaces();
            match self.next()? {
                b',' => {}
                c if c == end => return Some(()),
                _ => return None,
            }
        }
    }

    fn number(&mut self) -> Option<Json> {
        let part = |c: &&u8| c.is_ascii_digit() || b"+-.eE".contains(c);
        let len = self.text[self.at..].iter().take_while(part).count();
        let text = std::str::from_utf8(&self.text[self.at..self.at + len]).ok()?;
        self.at += len;
        if let Ok(v) = text.parse() {
            return Some(Json::Uint(v));
        }
        text.parse()
            .map(Json::Int)
            .or_else(|_| text.parse().map(Json::Real))
            .ok()
    }

    fn string(&mut self) -> Option<Vec<u8>> {
        self.take(b"\"")?;
        let mut out = Vec::new();
        loop {
            let rest = &self.text[self.at..];
            let plain = rest.iter().position(|c| matches!(c, b'"' | b'\\' | 0..=0x1F))?;
            out.extend_from_slice(&rest[..plain]);
            self.at += plain;
            match self.next()? {
                b'"' => return Some(out),
                b'\\' => out.extend_from_slice(self.escape()?.encode_utf8(&mut [0; 4]).as_bytes()),
                _ => return None,
            }
        }
    }

    fn escape(&mut self) -> Option<char> {
        Some(match self.next()? {
            c @ (b'"' | b'\\' | b'/') => c.into(),
            b'b' => '\x08',
            b'f' => '\x0C',
            b'n' => '\n',
            b'r' => '\r',
            b't' => '\t',
            b'u' => {
                let high = self.hex()?;
                if !(0xD800..0xDC00).contains(&high) {
                    return char::from_u32(high);
                }
                self.take(b"\\u")?;
                let low = self.hex()?.checked_sub(0xDC00).filter(|l| *l < 0x400)?;
                char::from_u32(0x10000 + ((high - 0xD800) << 10) + low)?
            }
            _ => return None,
        })
    }

    fn hex(&mut self) -> Option<u32> {
        let digits = self.text.get(self.at..self.at + 4)?;
        self.at += 4;
        u32::from_str_radix(std::str::from_utf8(digits).ok()?, 16).ok()
    }
}
