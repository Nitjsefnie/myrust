// Copyright (c) 2017, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/regexp/regexp_engine.cc, sql/regexp/errors.cc. What they call is the regular expression matcher of ICU,
// for which this is written anew, after its documentation: a backtracking matcher over code points.

//! Regular expressions with the syntax and the limits of ICU.
//! shortcut: of the properties of Unicode those of `char` and a few more are known; a table of them is due once a query uses others.

use errors::*;
use std::cell::Cell;
use std::collections::HashMap;
use std::sync::LazyLock;

pub const UREGEX_UNIX_LINES: u32 = 1;
pub const UREGEX_CASE_INSENSITIVE: u32 = 2;
pub const UREGEX_COMMENTS: u32 = 4;
pub const UREGEX_MULTILINE: u32 = 8;
pub const UREGEX_DOTALL: u32 = 32;
pub const UREGEX_UWORD: u32 = 256;

/// The number of the error in MySQL; line and offset where it is `ER_REGEXP_RULE_SYNTAX`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RegexpError(pub u32, pub u32, pub u32);

type Parsed<T> = Result<T, RegexpError>;

fn fail<T>(code: u32) -> Parsed<T> {
    Err(RegexpError(code, 0, 0))
}

/// A kind of characters.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Alpha,
    Alnum,
    Digit,
    Xdigit,
    Lower,
    Upper,
    Title,
    Space,
    Horizontal,
    Vertical,
    Blank,
    Punct,
    Graph,
    Print,
    Cntrl,
    Word,
    Ascii,
    Any,
    Number,
    Mark,
    Symbol,
    Separator,
    Letter,
}

fn is_mark(c: u32) -> bool {
    matches!(c, 0x300..=0x36f | 0x483..=0x489 | 0x591..=0x5bd | 0x64b..=0x65f | 0x1ab0..=0x1aff | 0x1dc0..=0x1dff | 0x20d0..=0x20ff
        | 0xfe00..=0xfe0f | 0xfe20..=0xfe2f)
}

fn is_punct(c: u32) -> bool {
    match c {
        0..0x80 => b"!\"#%&'()*,-./:;?@[\\]_{}".contains(&(c as u8)),
        0xa1 | 0xa7 | 0xab | 0xb6 | 0xb7 | 0xbb | 0xbf | 0x37e | 0x387 | 0x589 | 0x5be | 0x60c | 0x61b | 0x61f => true,
        0x2010..=0x2027 | 0x2030..=0x205e => !matches!(c, 0x2044 | 0x2052),
        0x3001..=0x3003 | 0x3008..=0x3011 | 0x3014..=0x301f | 0xff01..=0xff03 | 0xff05..=0xff0a | 0xff0c..=0xff0f => {
            true
        }
        0xff1a | 0xff1b | 0xff1f | 0xff20 | 0xff3b..=0xff3d | 0xff3f | 0xff5b | 0xff5d => true,
        _ => false,
    }
}

fn is_digit(c: u32) -> bool {
    matches!(c, 0x30..=0x39 | 0x660..=0x669 | 0x6f0..=0x6f9 | 0x7c0..=0x7c9 | 0x966..=0x96f | 0x9e6..=0x9ef | 0xe50..=0xe59 | 0xff10..=0xff19)
}

impl Kind {
    fn contains(self, wc: u32) -> bool {
        let Some(c) = char::from_u32(wc) else {
            return self == Kind::Any;
        };
        let space = c.is_whitespace();
        let control = c.is_control();
        match self {
            Kind::Alpha => c.is_alphabetic(),
            Kind::Letter => c.is_alphabetic() && !is_mark(wc),
            Kind::Alnum => c.is_alphabetic() || is_digit(wc),
            Kind::Digit => is_digit(wc),
            Kind::Xdigit => c.is_ascii_hexdigit() || is_digit(wc) || matches!(wc, 0xff21..=0xff26 | 0xff41..=0xff46),
            Kind::Lower => c.is_lowercase(),
            Kind::Upper => c.is_uppercase(),
            Kind::Title => matches!(wc, 0x1c5 | 0x1c8 | 0x1cb | 0x1f2),
            Kind::Space => space,
            Kind::Horizontal | Kind::Blank => c == '\t' || space && !Kind::Vertical.contains(wc),
            Kind::Vertical => matches!(wc, 0x0a..=0x0d | 0x85 | 0x2028 | 0x2029),
            Kind::Punct => is_punct(wc),
            Kind::Graph => !space && !control,
            Kind::Print => (!space || Kind::Blank.contains(wc) && c != '\t') && !control,
            Kind::Cntrl => control,
            Kind::Word => {
                c.is_alphabetic()
                    || is_mark(wc)
                    || is_digit(wc)
                    || matches!(wc, 0x5f | 0x203f | 0x2040 | 0x200c | 0x200d)
            }
            Kind::Ascii => c.is_ascii(),
            Kind::Any => true,
            Kind::Number => c.is_numeric(),
            Kind::Mark => is_mark(wc),
            Kind::Symbol => {
                c.is_ascii_punctuation() && !is_punct(wc)
                    || matches!(wc, 0xa2..=0xa6 | 0xa8 | 0xa9 | 0xac | 0xae..=0xb1 | 0xb4 | 0xd7 | 0xf7 | 0x20a0..=0x20cf | 0x2190..=0x23ff)
            }
            Kind::Separator => space && !control,
        }
    }

    /// The name of a property, as `\p{...}` and `[:...:]` take it.
    fn by_name(name: &str) -> Option<Kind> {
        let plain: String = name
            .chars()
            .filter(|c| !matches!(c, ' ' | '_' | '-'))
            .collect::<String>()
            .to_ascii_lowercase();
        let plain = plain.strip_prefix("is").filter(|p| p.len() > 2).unwrap_or(&plain);
        let plain = plain
            .strip_prefix("generalcategory=")
            .or(plain.strip_prefix("gc="))
            .unwrap_or(plain);
        Some(match plain {
            "alpha" | "alphabetic" => Kind::Alpha,
            "alnum" => Kind::Alnum,
            "l" | "letter" => Kind::Letter,
            "digit" | "nd" | "decimalnumber" => Kind::Digit,
            "xdigit" | "hexdigit" => Kind::Xdigit,
            "lower" | "ll" | "lowercase" | "lowercaseletter" => Kind::Lower,
            "upper" | "lu" | "uppercase" | "uppercaseletter" => Kind::Upper,
            "lt" | "titlecaseletter" => Kind::Title,
            "space" | "whitespace" => Kind::Space,
            "blank" => Kind::Blank,
            "punct" | "p" | "punctuation" => Kind::Punct,
            "graph" => Kind::Graph,
            "print" => Kind::Print,
            "cntrl" | "cc" | "control" => Kind::Cntrl,
            "word" => Kind::Word,
            "ascii" => Kind::Ascii,
            "any" => Kind::Any,
            "n" | "number" => Kind::Number,
            "m" | "mark" => Kind::Mark,
            "s" | "symbol" => Kind::Symbol,
            "z" | "separator" => Kind::Separator,
            _ => return None,
        })
    }
}

#[derive(Clone, Debug)]
enum Member {
    Range(u32, u32),
    Kind(Kind, bool),
    Set(Set),
}

/// `[...]`: a union, of which the last operations take away or keep.
#[derive(Clone, Debug, Default)]
struct Set {
    negated: bool,
    members: Vec<Member>,
    kept: Vec<Set>,
    removed: Vec<Set>,
}

/// `u_foldCase`: a letter that folds to several stays as it is.
fn fold(c: u32) -> u32 {
    if c < 0x80 {
        return u32::from((c as u8).to_ascii_lowercase());
    }
    let ch = match char::from_u32(c) {
        None | Some('ı') => return c,
        Some('\u{1fd3}') => '\u{390}',
        Some('\u{1fe3}') => '\u{3b0}',
        Some('ﬅ') => 'ﬆ',
        Some(ch) => ch,
    };
    let single = |mut chars: &mut dyn Iterator<Item = char>| (&mut chars).next().filter(|_| chars.next().is_none());
    let upper = single(&mut ch.to_uppercase()).unwrap_or(ch);
    single(&mut upper.to_lowercase()).unwrap_or(ch).into()
}

/// `ucase_toFullFolding`: 'ß' folds to "ss".
fn full_fold(c: u32, out: &mut Vec<u32>) {
    match char::from_u32(c) {
        Some('ẞ') => out.extend([0x73, 0x73]),
        Some(ch) if c >= 0x80 && ch != 'ı' => {
            out.extend(ch.to_uppercase().flat_map(char::to_lowercase).map(u32::from))
        }
        _ => out.push(fold(c)),
    }
}

/// How far the folded text goes that matches `folded`; `None` too where it would end within a letter that folds to several.
fn match_folded(folded: &[u32], text: &[u32]) -> Option<usize> {
    let (mut rest, mut length, mut letter) = (folded, 0, Vec::new());
    while !rest.is_empty() {
        letter.clear();
        full_fold(*text.get(length)?, &mut letter);
        rest = rest.strip_prefix(&letter[..])?;
        length += 1;
    }
    Some(length)
}

/// The letters beyond ASCII that fold to another one, by what they fold to.
static UNFOLDED: LazyLock<HashMap<u32, Vec<u32>>> = LazyLock::new(|| {
    let mut all: HashMap<u32, Vec<u32>> = HashMap::new();
    for c in 0x80..0x1f000 {
        let folded = fold(c);
        if folded != c {
            all.entry(folded).or_default().push(c);
        }
    }
    all
});

impl Set {
    fn has(&self, c: u32) -> bool {
        let found = self.members.iter().any(|m| match m {
            Member::Range(a, b) => (*a..=*b).contains(&c),
            Member::Kind(kind, negated) => kind.contains(c) != *negated,
            Member::Set(set) => set.has(c),
        });
        let found = found && self.kept.iter().all(|s| s.has(c)) && !self.removed.iter().any(|s| s.has(c));
        found != self.negated
    }

    fn matches(&self, c: u32, ignore_case: bool) -> bool {
        if !ignore_case {
            return self.has(c);
        }
        // `closeOver(USET_CASE_INSENSITIVE)`
        let positive = |c: u32| self.has(c) != self.negated;
        let folded = fold(c);
        let found = positive(c)
            || positive(folded)
            || folded < 0x80 && positive((folded as u8).to_ascii_uppercase().into())
            // Of the letters of ASCII only these two have others.
            || (folded >= 0x80 || matches!(folded, 0x6b | 0x73))
                && UNFOLDED.get(&folded).is_some_and(|all| all.iter().any(|&c| positive(c)));
        found != self.negated
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Greed {
    Greedy,
    Lazy,
    Possessive,
}

#[derive(Clone, Debug)]
enum Node {
    Char(u32, bool),
    /// Letters without regard to case, folded, more than one
    Folded(Vec<u32>),
    Any(u32),
    Set(Box<Set>, bool),
    /// `^`, `$`, `\A`, `\z`, `\Z`, `\G`, `\b`, `\B`, with the flags.
    At(char, u32),
    Group(usize, Box<Node>),
    Concat(Vec<Node>),
    Alt(Vec<Node>),
    Repeat(Box<Node>, u32, Option<u32>, Greed),
    BackRef(usize, bool),
    Look {
        ahead: bool,
        negated: bool,
        node: Box<Node>,
    },
    Atomic(Box<Node>),
    /// `\R`, `\X`
    Newline,
    Grapheme,
}

impl Node {
    /// How many characters it matches, at least and at most.
    fn width(&self) -> (u32, Option<u32>) {
        match self {
            Node::Char(..) | Node::Any(_) | Node::Set(..) => (1, Some(1)),
            Node::Folded(folded) => (1, Some(folded.len() as u32)),
            Node::At(..) | Node::Look { .. } => (0, Some(0)),
            Node::Group(_, n) | Node::Atomic(n) => n.width(),
            Node::Concat(list) => list.iter().map(Node::width).fold((0, Some(0)), |a, b| {
                (a.0 + b.0, a.1.zip(b.1).map(|(a, b)| a.saturating_add(b)))
            }),
            Node::Alt(list) => {
                let widths = list.iter().map(Node::width);
                widths
                    .reduce(|a, b| (a.0.min(b.0), a.1.zip(b.1).map(|(a, b)| a.max(b))))
                    .unwrap_or((0, Some(0)))
            }
            Node::Repeat(n, min, max, _) => {
                let (least, most) = n.width();
                (
                    least.saturating_mul(*min),
                    most.zip(*max).map(|(a, b)| a.saturating_mul(b)),
                )
            }
            Node::BackRef(..) => (0, None),
            Node::Newline => (1, Some(2)),
            Node::Grapheme => (1, None),
        }
    }
}

/// `RegexCompile::fixLiterals`: letters that stand together are folded and matched together.
fn fix_literals(list: Vec<Node>) -> Vec<Node> {
    let mut out: Vec<Node> = Vec::new();
    let mut folded = Vec::new();
    let end = |folded: &mut Vec<u32>, out: &mut Vec<Node>| match folded[..] {
        [] => {}
        [one] => {
            out.push(Node::Char(one, true));
            folded.clear();
        }
        _ => out.push(Node::Folded(std::mem::take(folded))),
    };
    for node in list {
        if let Node::Char(c, true) = node {
            full_fold(c, &mut folded);
            continue;
        }
        end(&mut folded, &mut out);
        // A single letter that is repeated can fold to several, too.
        out.push(match node {
            Node::Repeat(inner, min, max, greed) if matches!(*inner, Node::Char(_, true)) => {
                let inner = fix_literals(vec![*inner]).remove(0);
                Node::Repeat(Box::new(inner), min, max, greed)
            }
            node => node,
        });
    }
    end(&mut folded, &mut out);
    out
}

struct Parser<'a> {
    text: &'a [u32],
    at: usize,
    flags: u32,
    groups: usize,
    names: Vec<(String, usize)>,
}

impl Parser<'_> {
    fn syntax<T>(&self) -> Parsed<T> {
        let before = &self.text[..self.at.min(self.text.len())];
        let line = before.iter().filter(|c| **c == 10).count() as u32 + 1;
        let offset = before.iter().rev().take_while(|c| **c != 10).count() as u32;
        Err(RegexpError(ER_REGEXP_RULE_SYNTAX, line, offset))
    }
    fn peek(&self) -> Option<char> {
        self.text.get(self.at).map(|&c| char::from_u32(c).unwrap_or('\u{fffd}'))
    }
    fn next(&mut self) -> Option<char> {
        let c = self.peek();
        self.at += c.is_some() as usize;
        c
    }
    fn eat(&mut self, text: &str) -> bool {
        let is_next = text
            .chars()
            .map(u32::from)
            .eq(self.text[self.at..].iter().take(text.chars().count()).copied());
        if is_next {
            self.at += text.chars().count();
        }
        is_next
    }
    fn has(&self, flag: u32) -> bool {
        self.flags & flag != 0
    }

    fn alternation(&mut self) -> Parsed<Node> {
        let flags = self.flags;
        let mut list = vec![self.sequence()?];
        while self.eat("|") {
            list.push(self.sequence()?);
        }
        self.flags = flags;
        Ok(if list.len() == 1 {
            list.remove(0)
        } else {
            Node::Alt(list)
        })
    }

    fn sequence(&mut self) -> Parsed<Node> {
        let mut list = Vec::new();
        while let Some(c) = self.peek() {
            if matches!(c, '|' | ')') {
                break;
            }
            if self.has(UREGEX_COMMENTS) {
                if c.is_whitespace() {
                    self.at += 1;
                    continue;
                }
                if c == '#' {
                    while self.next().is_some_and(|c| c != '\n') {}
                    continue;
                }
            }
            if self.eat("\\Q") {
                while !self.eat("\\E") {
                    let Some(c) = self.next() else { break };
                    list.push(Node::Char(c as u32, self.has(UREGEX_CASE_INSENSITIVE)));
                }
                // What is repeated is the last letter.
                if let Some(last) = list.pop() {
                    list.push(self.quantifiers(last)?);
                }
                continue;
            }
            let is_comment = self.text[self.at..].starts_with(&['(', '?', '#'].map(u32::from));
            match self.atom()? {
                Some(node) => list.push(self.quantifiers(node)?),
                None if is_comment => {}
                // The letters before new flags and those behind them are matched apart.
                None => list.push(Node::Concat(Vec::new())),
            }
        }
        Ok(Node::Concat(fix_literals(list)))
    }

    fn quantifiers(&mut self, node: Node) -> Parsed<Node> {
        let (min, max) = match self.peek() {
            Some('*') => (0, None),
            Some('+') => (1, None),
            Some('?') => (0, Some(1)),
            Some('{') => {
                self.at += 1;
                let min = self.number()?;
                let max = match self.next() {
                    Some('}') => Some(min),
                    Some(',') if self.eat("}") => None,
                    Some(',') => {
                        let max = self.number()?;
                        if self.next() != Some('}') {
                            return fail(ER_REGEXP_BAD_INTERVAL);
                        }
                        Some(max)
                    }
                    _ => return fail(ER_REGEXP_BAD_INTERVAL),
                };
                self.at -= 1;
                if max.is_some_and(|max| max < min) {
                    return fail(ER_REGEXP_MAX_LT_MIN);
                }
                (min, max)
            }
            _ => return Ok(node),
        };
        self.at += 1;
        let greed = if self.eat("?") {
            Greed::Lazy
        } else if self.eat("+") {
            Greed::Possessive
        } else {
            Greed::Greedy
        };
        Ok(Node::Repeat(Box::new(node), min, max, greed))
    }

    fn number(&mut self) -> Parsed<u32> {
        let start = self.at;
        let mut value = 0u32;
        while let Some(digit) = self.peek().and_then(|c| c.to_digit(10)) {
            value = match value.checked_mul(10).and_then(|v| v.checked_add(digit)) {
                Some(v) if v <= i32::MAX as u32 => v,
                _ => return fail(ER_REGEX_NUMBER_TOO_BIG),
            };
            self.at += 1;
        }
        if self.at == start {
            fail(ER_REGEXP_BAD_INTERVAL)
        } else {
            Ok(value)
        }
    }

    fn group(&mut self, wrap: impl FnOnce(Box<Node>) -> Node) -> Parsed<Option<Node>> {
        let node = self.alternation()?;
        if !self.eat(")") {
            return fail(ER_REGEXP_MISMATCHED_PAREN);
        }
        Ok(Some(wrap(Box::new(node))))
    }

    fn look(&mut self, ahead: bool, negated: bool) -> Parsed<Option<Node>> {
        let node = self.group(|node| Node::Look { ahead, negated, node })?;
        if let Some(Node::Look { node, .. }) = &node
            && !ahead
            && node.width().1.is_none()
        {
            return fail(ER_REGEXP_LOOK_BEHIND_LIMIT);
        }
        Ok(node)
    }

    fn name(&mut self) -> Parsed<String> {
        let mut name = String::new();
        loop {
            match self.next() {
                Some('>') if !name.is_empty() => return Ok(name),
                Some(c) if c.is_ascii_alphabetic() || c.is_ascii_digit() && !name.is_empty() => name.push(c),
                _ if name.is_empty() => return self.syntax(),
                _ => return fail(ER_REGEXP_INVALID_CAPTURE_GROUP_NAME),
            }
        }
    }

    fn atom(&mut self) -> Parsed<Option<Node>> {
        let ignore_case = self.has(UREGEX_CASE_INSENSITIVE);
        let c = self.next().expect("the caller looked");
        Ok(Some(match c {
            '(' if self.eat("?:") => return self.group(Node::Atomicless),
            '(' if self.eat("?>") => return self.group(Node::Atomic),
            '(' if self.eat("?=") => return self.look(true, false),
            '(' if self.eat("?!") => return self.look(true, true),
            '(' if self.eat("?<=") => return self.look(false, false),
            '(' if self.eat("?<!") => return self.look(false, true),
            '(' if self.eat("?#") => {
                while let Some(c) = self.next() {
                    if c == ')' {
                        return Ok(None);
                    }
                }
                return fail(ER_REGEXP_MISMATCHED_PAREN);
            }
            '(' if self.peek() == Some('?') && self.text.get(self.at + 1) != Some(&('<' as u32)) => {
                self.at += 1;
                return self.inline_flags();
            }
            '(' => {
                self.groups += 1;
                let number = self.groups;
                if self.eat("?<") {
                    let name = self.name()?;
                    if self.names.iter().any(|n| n.0 == name) {
                        return fail(ER_REGEXP_INVALID_CAPTURE_GROUP_NAME);
                    }
                    self.names.push((name, number));
                }
                return self.group(|node| Node::Group(number, node));
            }
            '[' => Node::Set(Box::new(self.set()?), ignore_case),
            '.' => Node::Any(self.flags),
            '^' | '$' => Node::At(c, self.flags),
            '\\' => return self.escape().map(Some),
            '*' | '+' | '?' | '{' | '}' => return self.syntax(),
            c => Node::Char(c as u32, ignore_case),
        }))
    }

    /// `(?ims-x)`, `(?i:...)`
    fn inline_flags(&mut self) -> Parsed<Option<Node>> {
        let mut flags = self.flags;
        let mut on = true;
        loop {
            let flag = match self.next() {
                Some('i') => UREGEX_CASE_INSENSITIVE,
                Some('m') => UREGEX_MULTILINE,
                Some('s') => UREGEX_DOTALL,
                Some('d') => UREGEX_UNIX_LINES,
                Some('x') => UREGEX_COMMENTS,
                Some('w') => UREGEX_UWORD,
                Some('-') if on => {
                    on = false;
                    continue;
                }
                Some(')') => {
                    self.flags = flags;
                    return Ok(None);
                }
                Some(':') => {
                    let before = std::mem::replace(&mut self.flags, flags);
                    let node = self.group(Node::Atomicless)?;
                    self.flags = before;
                    return Ok(node);
                }
                None => return fail(ER_REGEXP_MISMATCHED_PAREN),
                Some(_) => return self.syntax(),
            };
            flags = if on { flags | flag } else { flags & !flag };
        }
    }

    /// The kind that `\d` and the like stand for.
    fn escaped_kind(&mut self, c: char) -> Parsed<Option<(Kind, bool)>> {
        let kind = match c.to_ascii_lowercase() {
            'd' => Kind::Digit,
            'w' => Kind::Word,
            's' => Kind::Space,
            'h' => Kind::Horizontal,
            'v' => Kind::Vertical,
            'p' => {
                let mut name = String::new();
                if !self.eat("{") {
                    return fail(ER_REGEXP_ILLEGAL_ARGUMENT);
                }
                loop {
                    match self.next() {
                        Some('}') => break,
                        Some(c) => name.push(c),
                        None => return fail(ER_REGEXP_ILLEGAL_ARGUMENT),
                    }
                }
                let negated = name.strip_prefix('^').map(str::to_owned);
                let Some(kind) = Kind::by_name(negated.as_deref().unwrap_or(&name)) else {
                    return fail(ER_REGEXP_ILLEGAL_ARGUMENT);
                };
                return Ok(Some((kind, (c == 'P') != negated.is_some())));
            }
            _ => return Ok(None),
        };
        Ok(Some((kind, c.is_ascii_uppercase())))
    }

    /// A character written with a backslash.
    fn escaped_char(&mut self, c: char) -> Parsed<u32> {
        let hex = |parser: &mut Self, least: usize, most: usize| {
            let mut value = 0;
            let mut digits = 0;
            while digits < most
                && let Some(digit) = parser.peek().and_then(|c| c.to_digit(16))
            {
                value = value << 4 | digit;
                digits += 1;
                parser.at += 1;
            }
            if digits < least {
                fail(ER_REGEXP_BAD_ESCAPE_SEQUENCE)
            } else {
                Ok(value)
            }
        };
        Ok(match c {
            'a' => 7,
            'e' => 0x1b,
            'f' => 12,
            'n' => 10,
            'r' => 13,
            't' => 9,
            'u' => hex(self, 4, 4)?,
            'U' => hex(self, 8, 8)?,
            'x' if self.peek() == Some('{') => {
                self.at += 1;
                let mut value = 0u32;
                loop {
                    match self.next() {
                        Some('}') => break value,
                        Some(c) => match c.to_digit(16) {
                            Some(digit) if value <= 0x10ffff => value = value << 4 | digit,
                            _ => return fail(ER_REGEXP_BAD_ESCAPE_SEQUENCE),
                        },
                        None => return fail(ER_REGEXP_BAD_ESCAPE_SEQUENCE),
                    }
                }
            }
            'x' => hex(self, 1, 2)?,
            '0' => {
                let mut value = 0;
                let mut digits = 0;
                while digits < 3
                    && let Some(digit) = self.peek().and_then(|c| c.to_digit(8))
                {
                    value = value << 3 | digit;
                    digits += 1;
                    self.at += 1;
                }
                if digits == 0 {
                    return fail(ER_REGEXP_BAD_ESCAPE_SEQUENCE);
                }
                value
            }
            'c' => self.next().map_or(0, |c| c as u32 & 0x1f),
            c if c.is_ascii_alphabetic() => return fail(ER_REGEXP_BAD_ESCAPE_SEQUENCE),
            c => c as u32,
        })
    }

    fn escape(&mut self) -> Parsed<Node> {
        let ignore_case = self.has(UREGEX_CASE_INSENSITIVE);
        let Some(c) = self.next() else {
            return fail(ER_REGEXP_BAD_ESCAPE_SEQUENCE);
        };
        if let Some((kind, negated)) = self.escaped_kind(c)? {
            let set = Set {
                members: vec![Member::Kind(kind, negated)],
                ..Default::default()
            };
            // Case counts for a property, not for the classes with one letter.
            return Ok(Node::Set(Box::new(set), ignore_case && c.eq_ignore_ascii_case(&'p')));
        }
        Ok(match c {
            'A' | 'z' | 'Z' | 'G' | 'b' | 'B' => Node::At(c, self.flags),
            'R' => Node::Newline,
            'X' => Node::Grapheme,
            'k' if self.eat("<") => {
                let name = self.name()?;
                match self.names.iter().find(|n| n.0 == name) {
                    Some(&(_, number)) => Node::BackRef(number, ignore_case),
                    None => return fail(ER_REGEXP_INVALID_CAPTURE_GROUP_NAME),
                }
            }
            '1'..='9' => {
                let mut number = c as usize - '0' as usize;
                // A further digit belongs to it while there are so many groups.
                let all = self.count_groups();
                while let Some(digit) = self.peek().and_then(|c| c.to_digit(10)) {
                    if number * 10 + digit as usize > all {
                        break;
                    }
                    number = number * 10 + digit as usize;
                    self.at += 1;
                }
                if number > all {
                    return fail(ER_REGEXP_INVALID_BACK_REF);
                }
                Node::BackRef(number, ignore_case)
            }
            c => Node::Char(self.escaped_char(c)?, ignore_case),
        })
    }

    /// The capturing groups of the whole pattern.
    fn count_groups(&self) -> usize {
        let char_at = |i: usize| self.text.get(i).copied().and_then(char::from_u32);
        let (mut count, mut i, mut in_set) = (0, 0, false);
        while let Some(c) = char_at(i) {
            match c {
                '\\' => i += 1,
                '[' => in_set = true,
                ']' => in_set = false,
                '(' if !in_set => {
                    let is_named = char_at(i + 2) == Some('<') && !matches!(char_at(i + 3), Some('=' | '!'));
                    count += (char_at(i + 1) != Some('?') || is_named) as usize;
                }
                _ => {}
            }
            i += 1;
        }
        count
    }

    fn set(&mut self) -> Parsed<Set> {
        let mut set = Set {
            negated: self.eat("^"),
            ..Default::default()
        };
        let mut is_first = true;
        loop {
            if self.eat("[:") {
                let negated = self.eat("^");
                let mut name = String::new();
                while !self.eat(":]") {
                    match self.next() {
                        Some(c) => name.push(c),
                        None => return fail(ER_REGEXP_MISSING_CLOSE_BRACKET),
                    }
                }
                match Kind::by_name(&name) {
                    Some(kind) => set.members.push(Member::Kind(kind, negated)),
                    None => return fail(ER_REGEXP_ILLEGAL_ARGUMENT),
                }
                is_first = false;
                continue;
            }
            for (operator, keeps) in [("&&", true), ("--", false)] {
                if !is_first && self.eat(operator) {
                    let other = if self.eat("[") {
                        self.set()?
                    } else {
                        self.rest_of_set()?
                    };
                    if keeps {
                        set.kept.push(other)
                    } else {
                        set.removed.push(other)
                    }
                }
            }
            let start = match self.next() {
                None => return fail(ER_REGEXP_MISSING_CLOSE_BRACKET),
                Some(']') if !is_first => return Ok(set),
                Some('[') => {
                    let inner = self.set()?;
                    set.members.push(Member::Set(inner));
                    is_first = false;
                    continue;
                }
                Some('\\') => match self.set_escape()? {
                    Ok((kind, negated)) => {
                        set.members.push(Member::Kind(kind, negated));
                        is_first = false;
                        continue;
                    }
                    Err(c) => c,
                },
                Some(c) => c as u32,
            };
            is_first = false;
            let is_range = self.peek() == Some('-')
                && !matches!(
                    self.text.get(self.at + 1).copied().and_then(char::from_u32),
                    None | Some(']' | '[' | '-')
                );
            if !is_range {
                set.members.push(Member::Range(start, start));
                continue;
            }
            self.at += 1;
            let end = match self.next() {
                Some('\\') => match self.set_escape()? {
                    Ok(_) => return fail(ER_REGEXP_INVALID_RANGE),
                    Err(c) => c,
                },
                Some(c) => c as u32,
                None => return fail(ER_REGEXP_MISSING_CLOSE_BRACKET),
            };
            if end < start {
                return fail(ER_REGEXP_INVALID_RANGE);
            }
            set.members.push(Member::Range(start, end));
        }
    }

    /// What stands behind `&&` or `--` without brackets of its own: all until the end of the set.
    fn rest_of_set(&mut self) -> Parsed<Set> {
        let set = self.set()?;
        self.at -= 1;
        Ok(set)
    }

    fn set_escape(&mut self) -> Parsed<Result<(Kind, bool), u32>> {
        let Some(c) = self.next() else {
            return fail(ER_REGEXP_BAD_ESCAPE_SEQUENCE);
        };
        match self.escaped_kind(c)? {
            Some(kind) => Ok(Ok(kind)),
            None if c == 'b' => Ok(Err(8)),
            None => Ok(Err(self.escaped_char(c)?)),
        }
    }
}

impl Node {
    /// A group that only holds together: the node itself.
    #[allow(non_snake_case, clippy::boxed_local)]
    fn Atomicless(node: Box<Node>) -> Node {
        *node
    }
}

#[derive(Clone, Debug)]
enum Op {
    One(Node),
    /// Goes on at the first place; at the second when that fails.
    Split(usize, usize),
    Jump(usize),
    Save(usize),
    /// A counter begins at 0.
    Count(usize),
    /// Counter, body, least, most, whether it is greedy: one more round, or on.
    Loop(usize, usize, u32, Option<u32>, bool),
    /// A round begins.
    Round(usize),
    /// Remembers the place; leaves the loop when a round has matched nothing.
    Mark(usize),
    LeaveIfEmpty(usize, usize, u32, usize),
    /// The operations up to `end` matched on their own.
    Look {
        ahead: bool,
        negated: bool,
        least: u32,
        most: u32,
        end: usize,
    },
    Atomic(usize),
    Match,
}

/// A compiled pattern.
#[derive(Clone, Debug)]
pub struct Regexp {
    code: Vec<Op>,
    groups: usize,
    counters: usize,
    names: Vec<(String, usize)>,
    breaks: Breaks,
}

/// ICU's iterators for `\X` and for `\b` with `(?w)`, made when a match first needs them. That leaves the warning
/// `U_USING_DEFAULT_WARNING` in `m_error_code`, until the next text is set.
#[derive(Clone, Debug, Default)]
struct Breaks {
    graphemes: Cell<bool>,
    words: Cell<bool>,
    warns: Cell<bool>,
}

impl Breaks {
    fn need(&self, iterator: &Cell<bool>) {
        if !iterator.replace(true) {
            self.warns.set(true);
        }
    }
}

struct Compiler {
    code: Vec<Op>,
    counters: usize,
}

impl Compiler {
    fn counter(&mut self) -> usize {
        self.counters += 1;
        self.counters - 1
    }

    fn node(&mut self, node: &Node) {
        match node {
            Node::Group(number, inner) => {
                self.code.push(Op::Save(number * 2));
                self.node(inner);
                self.code.push(Op::Save(number * 2 + 1));
            }
            Node::Concat(list) => list.iter().for_each(|n| self.node(n)),
            Node::Alt(list) => {
                let mut jumps = Vec::new();
                for (i, n) in list.iter().enumerate() {
                    if i + 1 == list.len() {
                        self.node(n);
                        break;
                    }
                    let split = self.code.len();
                    self.code.push(Op::Jump(0));
                    self.node(n);
                    jumps.push(self.code.len());
                    self.code.push(Op::Jump(0));
                    self.code[split] = Op::Split(split + 1, self.code.len());
                }
                let end = self.code.len();
                jumps.into_iter().for_each(|j| self.code[j] = Op::Jump(end));
            }
            Node::Repeat(inner, min, max, Greed::Possessive) => {
                let start = self.code.len();
                self.code.push(Op::Jump(0));
                self.node(&Node::Repeat(inner.clone(), *min, *max, Greed::Greedy));
                self.code[start] = Op::Atomic(self.code.len());
            }
            Node::Repeat(inner, min, max, greed) => {
                let is_greedy = *greed == Greed::Greedy;
                let split = |inside, out| {
                    if is_greedy {
                        Op::Split(inside, out)
                    } else {
                        Op::Split(out, inside)
                    }
                };
                if (*min, *max) == (0, Some(1)) {
                    let at = self.code.len();
                    self.code.push(Op::Jump(0));
                    self.node(inner);
                    self.code[at] = split(at + 1, self.code.len());
                    return;
                }
                let can_be_empty = inner.width().0 == 0;
                if max.is_none() && *min <= 1 && !can_be_empty {
                    let at = self.code.len();
                    if *min == 1 {
                        self.node(inner);
                        let end = self.code.len() + 1;
                        self.code.push(split(at, end));
                    } else {
                        self.code.push(Op::Jump(0));
                        self.node(inner);
                        self.code.push(Op::Jump(at));
                        self.code[at] = split(at + 1, self.code.len());
                    }
                    return;
                }
                let counter = self.counter();
                let mark = self.counter();
                self.code.push(Op::Count(counter));
                let jump = self.code.len();
                self.code.push(Op::Jump(0));
                let body = self.code.len();
                self.code.push(Op::Round(counter));
                self.code.push(Op::Mark(mark));
                self.node(inner);
                let leave = self.code.len();
                self.code.push(Op::Jump(0));
                self.code[jump] = Op::Jump(self.code.len());
                self.code.push(Op::Loop(counter, body, *min, *max, is_greedy));
                self.code[leave] = if can_be_empty {
                    Op::LeaveIfEmpty(mark, counter, *min, self.code.len())
                } else {
                    Op::Jump(leave + 1)
                };
            }
            Node::Look { ahead, negated, node } => {
                let (least, most) = node.width();
                let at = self.code.len();
                self.code.push(Op::Jump(0));
                self.node(node);
                self.code.push(Op::Match);
                self.code[at] = Op::Look {
                    ahead: *ahead,
                    negated: *negated,
                    least,
                    most: most.unwrap_or(0),
                    end: self.code.len(),
                };
            }
            Node::Atomic(node) => {
                let at = self.code.len();
                self.code.push(Op::Jump(0));
                self.node(node);
                self.code[at] = Op::Atomic(self.code.len());
            }
            one => self.code.push(Op::One(one.clone())),
        }
    }
}

/// The places of a match: of the whole, then of each group.
pub type Groups = Vec<Option<usize>>;

enum Undo {
    Branch(usize, usize),
    Save(usize, Option<usize>),
    Counter(usize, usize),
}

struct Matcher<'a> {
    code: &'a [Op],
    breaks: &'a Breaks,
    text: &'a [u32],
    saved: Groups,
    counters: Vec<usize>,
    last_end: usize,
    /// How many more branches may be kept: `regexp_time_limit`; and at one time: `regexp_stack_limit`.
    branches_left: i64,
    max_depth: usize,
    depth: usize,
}

fn is_newline(c: u32, unix: bool) -> bool {
    c == 10 || !unix && matches!(c, 0x0b..=0x0d | 0x85 | 0x2028 | 0x2029)
}

impl Matcher<'_> {
    fn is_at(&self, what: char, flags: u32, at: usize) -> bool {
        let text = self.text;
        let unix = flags & UREGEX_UNIX_LINES != 0;
        let newline = |i: usize| text.get(i).is_some_and(|&c| is_newline(c, unix));
        let is_word = |i: usize| text.get(i).is_some_and(|&c| Kind::Word.contains(c));
        let in_pair = |i: usize| i > 0 && text.get(i - 1) == Some(&13) && text.get(i) == Some(&10) && !unix;
        let at_last_newline = || newline(at) && !in_pair(at) && at + 1 + in_pair(at + 1) as usize == text.len();
        match what {
            'A' => at == 0,
            'z' => at == text.len(),
            'Z' => at == text.len() || at_last_newline(),
            'G' => at == self.last_end,
            '^' if flags & UREGEX_MULTILINE == 0 => at == 0,
            '^' => at == 0 || at < text.len() && newline(at - 1) && !in_pair(at),
            '$' if flags & UREGEX_MULTILINE == 0 => at == text.len() || at_last_newline(),
            '$' => at == text.len() || newline(at) && !in_pair(at),
            'b' | 'B' if flags & UREGEX_UWORD != 0 => {
                self.breaks.need(&self.breaks.words);
                ((at > 0 && is_word(at - 1)) != is_word(at)) == (what == 'b')
            }
            _ => ((at > 0 && is_word(at - 1)) != is_word(at)) == (what == 'b'),
        }
    }

    /// Where a node that is no more than one step ends.
    fn one(&self, node: &Node, at: usize) -> Option<usize> {
        let c = self.text.get(at).copied();
        let next = |fits: bool| fits.then_some(at + 1);
        match node {
            Node::Char(wanted, ignore_case) => {
                let c = c?;
                next(c == *wanted || *ignore_case && fold(c) == *wanted)
            }
            Node::Folded(folded) => match_folded(folded, &self.text[at..]).map(|length| at + length),
            Node::Any(flags) => {
                let c = c?;
                if flags & UREGEX_DOTALL != 0 {
                    let is_pair = c == 13 && self.text.get(at + 1) == Some(&10);
                    return Some(at + 1 + is_pair as usize);
                }
                next(!is_newline(c, flags & UREGEX_UNIX_LINES != 0))
            }
            Node::Set(set, ignore_case) => next(set.matches(c?, *ignore_case)),
            Node::At(what, flags) => self.is_at(*what, *flags, at).then_some(at),
            Node::BackRef(number, ignore_case) => {
                let (start, end) = (self.saved[number * 2]?, self.saved[number * 2 + 1]?);
                let wanted = &self.text[start..end];
                if *ignore_case {
                    let mut folded = Vec::new();
                    wanted.iter().for_each(|&c| full_fold(c, &mut folded));
                    return match_folded(&folded, &self.text[at..]).map(|length| at + length);
                }
                self.text[at..].starts_with(wanted).then_some(at + wanted.len())
            }
            Node::Newline => {
                let is_pair = c? == 13 && self.text.get(at + 1) == Some(&10);
                is_newline(c?, false).then_some(at + 1 + is_pair as usize)
            }
            Node::Grapheme => {
                c?;
                self.breaks.need(&self.breaks.graphemes);
                let marks = self.text[at + 1..].iter().take_while(|&&c| is_mark(c)).count();
                Some(at + 1 + marks)
            }
            _ => unreachable!("it has code of its own"),
        }
    }

    fn save(&mut self, undo: &mut Vec<Undo>, slot: usize, value: Option<usize>) {
        undo.push(Undo::Save(slot, std::mem::replace(&mut self.saved[slot], value)));
    }

    /// Runs from an operation to `Match` or to `stop`. `must_end`: where a look-behind has to end.
    fn run(&mut self, mut pc: usize, mut at: usize, stop: usize, must_end: Option<usize>) -> Parsed<Option<usize>> {
        let code = self.code;
        let mut undo: Vec<Undo> = Vec::new();
        loop {
            let mut failed = false;
            if pc == stop || matches!(code[pc], Op::Match) {
                if must_end.is_none_or(|end| end == at) {
                    return Ok(Some(at));
                }
                failed = true;
            } else {
                match &code[pc] {
                    Op::One(node) => match self.one(node, at) {
                        Some(next) => {
                            at = next;
                            pc += 1;
                        }
                        None => failed = true,
                    },
                    Op::Split(first, second) => {
                        self.branch(&mut undo, *second, at)?;
                        pc = *first;
                    }
                    Op::Jump(to) => pc = *to,
                    Op::Save(slot) => {
                        self.save(&mut undo, *slot, Some(at));
                        pc += 1;
                    }
                    Op::Count(counter) => {
                        undo.push(Undo::Counter(*counter, std::mem::take(&mut self.counters[*counter])));
                        pc += 1;
                    }
                    Op::Mark(counter) => {
                        undo.push(Undo::Counter(
                            *counter,
                            std::mem::replace(&mut self.counters[*counter], at),
                        ));
                        pc += 1;
                    }
                    Op::LeaveIfEmpty(mark, counter, min, out) => {
                        // The rounds that have to be are made, and count, though they are empty.
                        let may_leave = self.counters[*mark] == at && self.counters[*counter] >= *min as usize;
                        pc = if may_leave { *out } else { pc + 1 };
                    }
                    Op::Loop(counter, body, min, max, is_greedy) => {
                        let rounds = self.counters[*counter];
                        if max.is_some_and(|max| rounds >= max as usize) {
                            pc += 1;
                            continue;
                        }
                        if rounds < *min as usize {
                            pc = *body;
                        } else if *is_greedy {
                            self.branch(&mut undo, pc + 1, at)?;
                            pc = *body;
                        } else {
                            self.branch(&mut undo, *body, at)?;
                            pc += 1;
                        }
                    }
                    Op::Round(counter) => {
                        // `fTickCounter`: a round counts like a branch.
                        self.branches_left -= 1;
                        if self.branches_left < 0 {
                            return fail(ER_REGEXP_TIME_OUT);
                        }
                        undo.push(Undo::Counter(*counter, self.counters[*counter]));
                        self.counters[*counter] += 1;
                        pc += 1;
                    }
                    Op::Look {
                        ahead,
                        negated,
                        least,
                        most,
                        end,
                    } => {
                        let before = self.saved.clone();
                        let depth = self.depth;
                        let mut found = None;
                        if *ahead {
                            found = self.run(pc + 1, at, *end, None)?;
                        } else {
                            for length in *least as usize..=(*most as usize).min(at) {
                                found = self.run(pc + 1, at - length, *end, Some(at))?;
                                if found.is_some() {
                                    break;
                                }
                            }
                        }
                        self.depth = depth;
                        if found.is_some() == *negated {
                            failed = true;
                        } else {
                            let after = std::mem::replace(&mut self.saved, before);
                            if !negated {
                                for (slot, value) in after.into_iter().enumerate() {
                                    if self.saved[slot] != value {
                                        self.save(&mut undo, slot, value);
                                    }
                                }
                            }
                            pc = *end;
                        }
                    }
                    Op::Atomic(end) => {
                        let before = self.saved.clone();
                        let depth = self.depth;
                        let found = self.run(pc + 1, at, *end, None)?;
                        self.depth = depth;
                        let after = std::mem::replace(&mut self.saved, before);
                        match found {
                            Some(next) => {
                                for (slot, value) in after.into_iter().enumerate() {
                                    if self.saved[slot] != value {
                                        self.save(&mut undo, slot, value);
                                    }
                                }
                                at = next;
                                pc = *end;
                            }
                            None => failed = true,
                        }
                    }
                    Op::Match => unreachable!("it was looked at first"),
                }
            }
            if failed {
                loop {
                    match undo.pop() {
                        None => return Ok(None),
                        Some(Undo::Save(slot, value)) => self.saved[slot] = value,
                        Some(Undo::Counter(counter, value)) => self.counters[counter] = value,
                        Some(Undo::Branch(to, place)) => {
                            self.depth -= 1;
                            (pc, at) = (to, place);
                            break;
                        }
                    }
                }
            }
        }
    }

    fn branch(&mut self, undo: &mut Vec<Undo>, to: usize, at: usize) -> Parsed<()> {
        self.branches_left -= 1;
        self.depth += 1;
        if self.branches_left < 0 {
            return fail(ER_REGEXP_TIME_OUT);
        }
        if self.depth > self.max_depth {
            return fail(ER_REGEXP_STACK_OVERFLOW);
        }
        undo.push(Undo::Branch(to, at));
        Ok(())
    }
}

/// The limits of a search: `regexp_time_limit`, 0 for none, and `regexp_stack_limit`.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    pub time: i64,
    pub stack: i64,
}

impl Regexp {
    /// `uregex_open`
    pub fn new(pattern: &[u32], flags: u32) -> Parsed<Regexp> {
        let mut parser = Parser {
            text: pattern,
            at: 0,
            flags,
            groups: 0,
            names: Vec::new(),
        };
        let node = parser.alternation()?;
        if parser.at < pattern.len() {
            // A parenthesis that nothing has opened.
            return fail(ER_REGEXP_MISMATCHED_PAREN);
        }
        let mut compiler = Compiler {
            code: Vec::new(),
            counters: 0,
        };
        compiler.node(&node);
        compiler.code.push(Op::Match);
        Ok(Regexp {
            code: compiler.code,
            groups: parser.groups,
            counters: compiler.counters,
            names: parser.names,
            breaks: Breaks::default(),
        })
    }

    /// `check_icu_status(m_error_code)`: whether it tells that the library used its default locale.
    pub fn used_default_locale(&self) -> bool {
        self.breaks.warns.get()
    }

    /// `uregex_find`: the first match from a place on. `last_end` is where the last one ended (`\G`).
    fn find_from(&self, text: &[u32], start: usize, last_end: usize, limits: Limits) -> Parsed<Option<Groups>> {
        const TIMER_INITIAL_VALUE: i64 = 10_000;
        let frame = 8 * (2 + 3 * self.groups + self.counters) as i64;
        let mut matcher = Matcher {
            code: &self.code,
            breaks: &self.breaks,
            text,
            saved: Vec::new(),
            counters: vec![0; self.counters],
            last_end,
            branches_left: if limits.time > 0 {
                limits.time * TIMER_INITIAL_VALUE
            } else {
                i64::MAX
            },
            max_depth: if limits.stack > 0 {
                (limits.stack / frame) as usize
            } else {
                usize::MAX
            },
            depth: 0,
        };
        for at in start..=text.len() {
            matcher.saved = vec![None; self.groups * 2 + 2];
            matcher.depth = 0;
            if let Some(end) = matcher.run(0, at, usize::MAX, None)? {
                matcher.saved[0] = Some(at);
                matcher.saved[1] = Some(end);
                return Ok(Some(matcher.saved));
            }
        }
        Ok(None)
    }

    /// `Regexp_engine::Matches`: the match with this number, from 1, at or behind a place.
    pub fn find(&self, text: &[u32], start: usize, occurrence: i64, limits: Limits) -> Parsed<Option<Groups>> {
        self.breaks.warns.set(false);
        let mut found = self.find_from(text, start, start, limits)?;
        for _ in 1..occurrence {
            let Some(groups) = found else { break };
            found = self.find_next(text, &groups, limits)?;
        }
        Ok(found)
    }

    /// `uregex_findNext`: an empty match is not found again.
    fn find_next(&self, text: &[u32], last: &Groups, limits: Limits) -> Parsed<Option<Groups>> {
        let (start, end) = (last[0].unwrap_or(0), last[1].unwrap_or(0));
        let from = end + (start == end) as usize;
        if from > text.len() {
            Ok(None)
        } else {
            self.find_from(text, from, end, limits)
        }
    }

    /// `Regexp_engine::Replace`: `occurrence` 0 is every match.
    pub fn replace(
        &self,
        text: &[u32],
        replacement: &[u32],
        start: usize,
        occurrence: i64,
        limits: Limits,
    ) -> Parsed<Vec<u32>> {
        // As in MySQL nothing is found in an empty text, though the pattern may match nothing.
        if text.is_empty() {
            return Ok(Vec::new());
        }
        let mut copied = start;
        let mut found = self.find(text, start, 1, limits)?;
        for _ in 1..occurrence {
            let Some(groups) = found else { break };
            copied = groups[1].unwrap_or(copied);
            found = self.find_next(text, &groups, limits)?;
        }
        if found.is_none() {
            self.breaks.warns.set(false);
            return Ok(text.to_vec());
        }
        // `AppendHead` copies nothing while there is a warning.
        let head = if self.used_default_locale() { 0 } else { copied };
        let mut out = text[..head].to_vec();
        while let Some(groups) = found {
            out.extend_from_slice(&text[copied..groups[0].unwrap_or(copied)]);
            self.append_replacement(text, replacement, &groups, &mut out)?;
            copied = groups[1].unwrap_or(copied);
            if occurrence != 0 {
                break;
            }
            found = self.find_next(text, &groups, limits)?;
        }
        out.extend_from_slice(&text[copied..]);
        // A buffer that is full or had to grow has left another status.
        if out.len() >= text.len() {
            self.breaks.warns.set(false);
        }
        Ok(out)
    }

    /// `uregex_appendReplacement`: `$1` and `${name}` are groups, a backslash takes the meaning of what follows.
    fn append_replacement(&self, text: &[u32], replacement: &[u32], groups: &Groups, out: &mut Vec<u32>) -> Parsed<()> {
        let mut chars = replacement.iter().copied().peekable();
        let digit = |c: u32| char::from_u32(c).and_then(|c| c.to_digit(10));
        while let Some(c) = chars.next() {
            if c == '\\' as u32 {
                match chars.next() {
                    Some(next) => out.push(next),
                    None => break,
                }
                continue;
            }
            if c != '$' as u32 {
                out.push(c);
                continue;
            }
            let number = if let Some(first) = chars.peek().copied().and_then(digit) {
                chars.next();
                let mut number = first as usize;
                if number > self.groups {
                    return fail(ER_REGEXP_INDEX_OUTOFBOUNDS_ERROR);
                }
                while let Some(next) = chars.peek().copied().and_then(digit) {
                    if number * 10 + next as usize > self.groups {
                        break;
                    }
                    number = number * 10 + next as usize;
                    chars.next();
                }
                number
            } else if chars.next_if(|c| *c == '{' as u32).is_some() {
                let name: String = chars
                    .by_ref()
                    .take_while(|c| *c != '}' as u32)
                    .filter_map(char::from_u32)
                    .collect();
                match self.names.iter().find(|n| n.0 == name) {
                    Some(&(_, number)) => number,
                    None => return fail(ER_REGEXP_INVALID_CAPTURE_GROUP_NAME),
                }
            } else {
                return fail(ER_REGEXP_INVALID_CAPTURE_GROUP_NAME);
            };
            if let (Some(start), Some(end)) = (groups[number * 2], groups[number * 2 + 1]) {
                out.extend_from_slice(&text[start..end]);
            }
        }
        Ok(())
    }
}
