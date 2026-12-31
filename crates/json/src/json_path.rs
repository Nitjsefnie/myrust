// Copyright (c) 2015, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql-common/json_path.h, sql-common/json_path.cc.

//! Paths: `$.a[last-1]**.b`.

use crate::json_parse::{Handler, SyntaxCheck, read};
use crate::{JsonDom, JsonWrapper, double_quote};
use strings::my_charset_utf8mb4_bin;

/// An index as a path has it: from the start or from the end.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Index {
    pub index: usize,
    pub from_end: bool,
}

/// `Json_array_index`: a place in an array of a certain length.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ArrayIndex {
    pub position: usize,
    pub within_bounds: bool,
}

impl Index {
    pub fn position(self, array_length: usize) -> ArrayIndex {
        let within_bounds = self.index < array_length;
        ArrayIndex {
            position: match self.from_end {
                true if within_bounds => array_length - self.index - 1,
                true => 0,
                false => self.index.min(array_length),
            },
            within_bounds,
        }
    }

    fn write(self, buf: &mut Vec<u8>) {
        if !self.from_end {
            buf.extend(self.index.to_string().bytes());
            return;
        }
        buf.extend(b"last");
        if self.index > 0 {
            buf.extend(format!("-{}", self.index).bytes());
        }
    }
}

/// `Json_path_leg`
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PathLeg {
    Member(Box<[u8]>),
    ArrayCell(Index),
    ArrayRange(Index, Index),
    MemberWildcard,
    ArrayCellWildcard,
    Ellipsis,
}

impl PathLeg {
    pub fn cell(index: usize) -> PathLeg {
        PathLeg::ArrayCell(Index { index, from_end: false })
    }

    /// `is_autowrap`: it finds a value that is no array, as if that were the only element of one.
    pub fn is_autowrap(&self) -> bool {
        match self {
            PathLeg::ArrayCell(index) => index.position(1).within_bounds,
            PathLeg::ArrayRange(..) => !self.array_range(1).is_empty(),
            _ => false,
        }
    }

    /// `get_array_range`
    pub fn array_range(&self, array_length: usize) -> std::ops::Range<usize> {
        let PathLeg::ArrayRange(first, last) = self else {
            return 0..array_length;
        };
        let begin = first.position(array_length).position;
        let last = last.position(array_length);
        let end = last.position + last.within_bounds as usize;
        // The first may lie behind the last, as in `[last to 0]`.
        begin..end.max(begin)
    }

    /// `to_string`
    pub fn write(&self, buf: &mut Vec<u8>) {
        match self {
            PathLeg::Member(name) => {
                buf.push(b'.');
                if is_ecmascript_identifier(name) {
                    buf.extend(name);
                } else {
                    double_quote(name, buf);
                }
            }
            PathLeg::ArrayCell(index) => {
                buf.push(b'[');
                index.write(buf);
                buf.push(b']');
            }
            PathLeg::ArrayRange(first, last) => {
                buf.push(b'[');
                first.write(buf);
                buf.extend(b" to ");
                last.write(buf);
                buf.push(b']');
            }
            PathLeg::MemberWildcard => buf.extend(b".*"),
            PathLeg::ArrayCellWildcard => buf.extend(b"[*]"),
            PathLeg::Ellipsis => buf.extend(b"**"),
        }
    }
}

/// `Json_path`
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct JsonPath {
    pub legs: Vec<PathLeg>,
}

impl JsonPath {
    /// `to_string`
    pub fn write(&self, buf: &mut Vec<u8>) {
        buf.push(b'$');
        self.legs.iter().for_each(|leg| leg.write(buf));
    }

    /// `can_match_many`
    pub fn can_match_many(&self) -> bool {
        self.legs
            .iter()
            .any(|leg| !matches!(leg, PathLeg::Member(_) | PathLeg::ArrayCell(_)))
    }
}

struct Stream<'t> {
    text: &'t [u8],
    pos: usize,
}

type Step<T> = Option<T>;

impl Stream<'_> {
    fn peek(&self) -> Option<u8> {
        self.text.get(self.pos).copied()
    }

    fn read(&mut self) -> Option<u8> {
        let c = self.peek()?;
        self.pos += 1;
        Some(c)
    }

    fn take(&mut self, c: u8) -> bool {
        let found = self.peek() == Some(c);
        self.pos += found as usize;
        found
    }

    fn skip_whitespace(&mut self) {
        while self.peek().is_some_and(is_whitespace) {
            self.pos += 1;
        }
    }

    fn path(&mut self) -> Step<Vec<PathLeg>> {
        let mut legs = Vec::new();
        self.skip_whitespace();
        (self.read()? == b'$').then_some(())?;
        self.skip_whitespace();
        while let Some(c) = self.peek() {
            legs.push(match c {
                b'[' => self.array_leg()?,
                b'.' => self.member_leg()?,
                b'*' => self.ellipsis_leg()?,
                _ => return None,
            });
            self.skip_whitespace();
        }
        (legs.last() != Some(&PathLeg::Ellipsis)).then_some(legs)
    }

    fn ellipsis_leg(&mut self) -> Step<PathLeg> {
        self.pos += 1;
        let good = self.read()? == b'*' && self.peek()? != b'*';
        good.then_some(PathLeg::Ellipsis)
    }

    fn array_index(&mut self) -> Step<Index> {
        let from_end = self.text[self.pos..].starts_with(b"last");
        if from_end {
            self.pos += 4;
            self.skip_whitespace();
            if !self.take(b'-') {
                return Some(Index { index: 0, from_end });
            }
            self.skip_whitespace();
        }
        self.peek().filter(u8::is_ascii_digit)?;
        let start = self.pos;
        let digits = self.text[start..].iter().take_while(|c| c.is_ascii_digit());
        let index = digits
            .clone()
            .fold(0u64, |v, d| (v * 10 + u64::from(d - b'0')).min(1 << 40));
        if index > u32::MAX.into() {
            return None;
        }
        self.pos = start + digits.count();
        Some(Index {
            index: index as usize,
            from_end,
        })
    }

    fn array_leg(&mut self) -> Step<PathLeg> {
        self.pos += 1;
        self.skip_whitespace();
        self.peek()?;
        let leg = if self.take(b'*') {
            PathLeg::ArrayCellWildcard
        } else {
            let first = self.array_index()?;
            self.skip_whitespace();
            self.peek()?;
            let rest = &self.text[self.pos..];
            let is_range = rest.len() > 3
                && is_whitespace(self.text[self.pos - 1])
                && rest.starts_with(b"to")
                && is_whitespace(rest[2]);
            if is_range {
                self.pos += 3;
                self.skip_whitespace();
                let last = self.array_index()?;
                let is_backwards = first.from_end == last.from_end
                    && if first.from_end {
                        first.index < last.index
                    } else {
                        last.index < first.index
                    };
                if is_backwards {
                    return None;
                }
                PathLeg::ArrayRange(first, last)
            } else {
                PathLeg::ArrayCell(first)
            }
        };
        self.skip_whitespace();
        (self.read()? == b']').then_some(leg)
    }

    fn member_leg(&mut self) -> Step<PathLeg> {
        self.pos += 1;
        self.skip_whitespace();
        self.peek()?;
        if self.take(b'*') {
            return Some(PathLeg::MemberWildcard);
        }
        let rest = &self.text[self.pos..];
        let end = find_end_of_member_name(rest);
        self.pos += end;
        let name = if rest[0] == b'"' {
            parse_name(&rest[..end])?
        } else {
            let mut quoted = Vec::with_capacity(end + 2);
            quoted.push(b'"');
            quoted.extend(&rest[..end]);
            quoted.push(b'"');
            let name = parse_name(&quoted)?;
            is_ecmascript_identifier(&name).then_some(name)?
        };
        Some(PathLeg::Member(name))
    }
}

/// `parse_path`. `Err`: the index of the character where the text stops being a path.
pub fn parse_path(text: &[u8]) -> Result<JsonPath, usize> {
    let mut stream = Stream { text, pos: 0 };
    match stream.path() {
        Some(legs) => Ok(JsonPath { legs }),
        None => Err(stream.pos),
    }
}

fn is_whitespace(c: u8) -> bool {
    matches!(c, b' ' | 9..=13)
}

fn find_end_of_member_name(text: &[u8]) -> usize {
    if text[0] != b'"' {
        let end = |&c: &u8| is_whitespace(c) || matches!(c, b'[' | b'.' | b'*');
        return text.iter().position(end).unwrap_or(text.len());
    }
    let mut i = 1;
    while i < text.len() {
        match text[i] {
            b'\\' => i += 2,
            b'"' => return i + 1,
            _ => i += 1,
        }
    }
    text.len()
}

/// `MemberNameHandler`: nothing but a string.
#[derive(Default)]
struct NameHandler {
    name: Option<Box<[u8]>>,
    no: SyntaxCheck,
}

impl Handler for NameHandler {
    fn string(&mut self, v: &[u8]) -> bool {
        self.name = Some(v.into());
        true
    }
    fn null(&mut self) -> bool {
        false
    }
    fn bool(&mut self, _: bool) -> bool {
        false
    }
    fn int(&mut self, _: i64) -> bool {
        false
    }
    fn uint(&mut self, _: u64) -> bool {
        false
    }
    fn double(&mut self, _: f64) -> bool {
        false
    }
    fn start_object(&mut self) -> bool {
        false
    }
    fn key(&mut self, _: &[u8]) -> bool {
        false
    }
    fn end_object(&mut self, _: usize) -> bool {
        false
    }
    fn start_array(&mut self) -> bool {
        false
    }
    fn end_array(&mut self, _: usize) -> bool {
        false
    }
    fn too_deep(&self) -> bool {
        self.no.too_deep
    }
}

fn parse_name(text: &[u8]) -> Option<Box<[u8]>> {
    let (handler, result) = read(text, NameHandler::default());
    result.ok()?;
    handler.name
}

/// Whether a member's name needs no quotes. The letters are those that MySQL's `my_isalpha` knows, which looks at the low byte only.
pub fn is_ecmascript_identifier(name: &[u8]) -> bool {
    let Ok(text) = std::str::from_utf8(name) else {
        return false;
    };
    let is_letter = |c: char| !is_combining(c) && my_charset_utf8mb4_bin.isalpha(c as u32 as u8);
    let is_digit = |c: char| my_charset_utf8mb4_bin.isdigit(c as u32 as u8);
    !text.is_empty()
        && text.chars().enumerate().all(|(i, c)| {
            is_letter(c)
                || matches!(c, '$' | '_')
                || i > 0
                    && (is_combining(c)
                        || is_digit(c)
                        || matches!(
                            c,
                            '\u{203F}'
                                | '\u{2040}'
                                | '\u{2054}'
                                | '\u{FE33}'
                                | '\u{FE34}'
                                | '\u{FE4D}'
                                | '\u{FE4E}'
                                | '\u{FE4F}'
                                | '\u{FF3F}'
                                | '\u{200C}'
                                | '\u{200D}'
                        ))
        })
}

fn is_combining(c: char) -> bool {
    ('\u{300}'..='\u{36F}').contains(&c)
}

/// `clone_without_autowrapping`: without the legs that would only wrap a value of this document.
pub fn clone_without_autowrapping(path: &JsonPath, doc: &mut JsonWrapper) -> Option<JsonPath> {
    let mut legs: Vec<PathLeg> = Vec::with_capacity(path.legs.len());
    for leg in &path.legs {
        if leg.is_autowrap() {
            let hits = doc.seek(&legs, false, true)?;
            if hits.first().is_some_and(|hit| !hit.is_array()) {
                continue;
            }
        }
        legs.push(leg.clone());
    }
    Some(JsonPath { legs })
}

impl JsonDom {
    /// `Json_dom::get_location` of every value for which `f` says so.
    pub fn locations(&self, mut f: impl FnMut(&JsonDom) -> bool) -> Vec<JsonPath> {
        let mut found = Vec::new();
        self.walk(&mut JsonPath::default(), &mut |dom, path| {
            if f(dom) {
                found.push(path.clone());
            }
            true
        });
        found
    }
}
