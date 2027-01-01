// Copyright (c) 2003, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, strings/xml.cc, sql/item_xmlfunc.cc (parse_xml).

//! XML as MySQL reads it: every tag, attribute and text of a document in a list, in the order of the text.

use std::ops::Range;

/// `my_xml_node_type`
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NodeType {
    Tag,
    Attr,
    Text,
}

/// `MY_XML_NODE`: places are bytes of the document.
#[derive(Clone, Debug)]
pub struct Node {
    /// 0 is the root.
    pub level: u32,
    pub kind: NodeType,
    pub parent: usize,
    /// The name, or the text.
    pub text: Range<usize>,
    /// Where the tag ends.
    pub tagend: usize,
}

/// `ParsedXML` with the text it is made of.
#[derive(Debug, Default)]
pub struct Document {
    pub text: Vec<u8>,
    pub nodes: Vec<Node>,
}

impl Document {
    pub fn text_of(&self, node: &Node) -> &[u8] {
        &self.text[node.text.clone()]
    }

    /// What lies under a node, each with its number.
    pub fn below(&self, num: usize) -> impl Iterator<Item = (usize, &Node)> {
        let level = self.nodes[num].level;
        let after = self.nodes.iter().enumerate().skip(num + 1);
        after.take_while(move |(_, node)| node.level > level)
    }

    /// The texts right under a node
    pub fn texts(&self, num: usize) -> impl Iterator<Item = &[u8]> {
        let texts = self.below(num);
        let texts = texts.filter(move |(_, n)| n.parent == num && n.kind == NodeType::Text);
        texts.map(|(_, n)| self.text_of(n))
    }

    /// `parse_xml`. The error is the text of the warning.
    pub fn parse(text: Vec<u8>) -> Result<Document, Vec<u8>> {
        let mut parser = Parser {
            text: &text,
            cur: 0,
            nodes: Vec::new(),
            error: Vec::new(),
            names: Vec::new(),
            open: Vec::new(),
            parent: 0,
        };
        let done = parser.enter(NodeType::Tag, 0..0).and_then(|()| parser.parse());
        if done.is_err() {
            let head = format!("parse error at line {} pos {}: ", parser.line() + 1, parser.pos() + 1);
            let mut message = [head.as_bytes(), &parser.error].concat();
            message.truncate(126);
            return Err(message);
        }
        let nodes = parser.nodes;
        Ok(Document { text, nodes })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Lex {
    Unknown,
    Eof,
    String,
    Ident,
    Comment,
    Cdata,
    CdataUnterminated,
    /// One of `?=/<>!`, or a byte 0.
    Sign(u8),
}

impl Lex {
    /// `lex2str`
    fn name(self) -> &'static str {
        match self {
            Lex::Eof => "END-OF-INPUT",
            Lex::String => "STRING",
            Lex::Ident => "IDENT",
            Lex::Cdata => "CDATA",
            Lex::CdataUnterminated => "unterminated CDATA",
            Lex::Comment => "COMMENT",
            Lex::Sign(b'=') => "'='",
            Lex::Sign(b'<') => "'<'",
            Lex::Sign(b'>') => "'>'",
            Lex::Sign(b'/') => "'/'",
            Lex::Sign(b'?') => "'?'",
            Lex::Sign(b'!') => "'!'",
            _ => "unknown token",
        }
    }
}

fn is_space(c: u8) -> bool {
    matches!(c, b' ' | b'\t' | b'\n' | b'\r')
}

fn is_id0(c: u8) -> bool {
    c.is_ascii_alphabetic() || matches!(c, b'_' | b':') || c >= 0x80
}

fn is_id1(c: u8) -> bool {
    is_id0(c) || c.is_ascii_digit() || matches!(c, b'-' | b'.')
}

/// The error stands in `Parser::error`.
struct Failed;

type Parsed = Result<(), Failed>;

/// `MY_XML_PARSER` and `MY_XML_USER_DATA`
struct Parser<'a> {
    text: &'a [u8],
    cur: usize,
    nodes: Vec<Node>,
    error: Vec<u8>,
    /// `attr`: the names of what is open.
    names: Vec<Range<usize>>,
    /// `pos`: the nodes that are open.
    open: Vec<usize>,
    parent: usize,
}

impl Parser<'_> {
    fn fail(&mut self, text: impl Into<Vec<u8>>) -> Parsed {
        self.error = text.into();
        Err(Failed)
    }

    fn unexpected(&mut self, lex: Lex, wanted: &str) -> Parsed {
        self.fail(format!("{} unexpected ({wanted} wanted)", lex.name()))
    }

    /// `my_xml_error_lineno`
    fn line(&self) -> usize {
        self.text[..self.cur].iter().filter(|c| **c == b'\n').count()
    }

    /// `my_xml_error_pos`
    fn pos(&self) -> usize {
        let line = self.text[..self.cur].iter().rposition(|c| *c == b'\n');
        self.cur - line.unwrap_or(0)
    }

    /// `my_xml_scan`
    fn scan(&mut self) -> (Lex, Range<usize>) {
        let text = self.text;
        self.cur += text[self.cur..].iter().take_while(|c| is_space(**c)).count();
        let from = self.cur;
        let rest = &text[from..];
        let Some(&first) = rest.first() else {
            return (Lex::Eof, from..from);
        };
        let find = |what: &[u8], after: usize| {
            let at = rest.get(after..)?.windows(what.len()).position(|w| w == what)?;
            Some(from + after + at + what.len())
        };
        if rest.starts_with(b"<!--") {
            self.cur = find(b"-->", 0).unwrap_or(text.len());
            return (Lex::Comment, from..self.cur);
        }
        if rest.starts_with(b"<![CDATA[") {
            let end = find(b"]]>", 9);
            self.cur = end.unwrap_or(text.len());
            let lex = end.map_or(Lex::CdataUnterminated, |_| Lex::Cdata);
            return (lex, from..self.cur);
        }
        // `strchr` finds the end of the string, too.
        if b"?=/<>!\0".contains(&first) {
            self.cur += 1;
            return (Lex::Sign(first), from..self.cur);
        }
        if matches!(first, b'"' | b'\'') {
            let end = rest[1..].iter().position(|c| *c == first);
            let end = end.map_or(text.len(), |n| from + 1 + n);
            self.cur = (end + 1).min(text.len());
            return (Lex::String, from + 1..end);
        }
        if is_id0(first) {
            self.cur += 1 + rest[1..].iter().take_while(|c| is_id1(**c)).count();
            return (Lex::Ident, from..self.cur);
        }
        (Lex::Unknown, from..from)
    }

    /// `my_xml_enter`, `xml_enter`
    fn enter(&mut self, kind: NodeType, name: Range<usize>) -> Parsed {
        const MAX_LEVEL: usize = 256;
        // The root is opened without the parser.
        if !self.nodes.is_empty() {
            self.names.push(name.clone());
        }
        let level = self.open.len();
        let num = self.nodes.len();
        if level >= MAX_LEVEL - 1 {
            return Err(Failed);
        }
        self.nodes.push(Node {
            level: level as u32,
            kind,
            parent: self.parent,
            text: name,
            tagend: 0,
        });
        self.parent = num;
        self.open.push(num);
        Ok(())
    }

    /// `xml_value`
    fn value(&mut self, text: Range<usize>) {
        self.nodes.push(Node {
            level: self.open.len() as u32,
            kind: NodeType::Text,
            parent: self.parent,
            text,
            tagend: 0,
        });
    }

    /// `my_xml_leave`, `xml_leave`. Names are told apart by their length alone.
    fn leave(&mut self, name: Option<Range<usize>>) -> Parsed {
        let wanted = self.names.last().cloned().unwrap_or(0..0);
        if let Some(name) = name.filter(|name| name.len() != wanted.len()) {
            let short = |r: Range<usize>| &self.text[r.start..r.end.min(r.start + 31)];
            let mut text = [b"'</", short(name), b">' unexpected ("].concat();
            if wanted.is_empty() {
                text.extend(b"END-OF-INPUT wanted)");
            } else {
                text.extend([b"'</", short(wanted), b">' wanted)"].concat());
            }
            return self.fail(text);
        }
        self.names.pop();
        // More may be closed than was opened: `</>` has no name, but a tag without one does not come here.
        if let Some(num) = self.open.pop() {
            self.parent = self.nodes[num].parent;
            self.nodes[num].tagend = self.cur;
        }
        Ok(())
    }

    /// `my_xml_parse`
    fn parse(&mut self) -> Parsed {
        while let Some(&c) = self.text.get(self.cur) {
            if c == b'<' {
                self.markup()?;
                continue;
            }
            let from = self.cur;
            self.cur += self.text[from..].iter().take_while(|c| **c != b'<').count();
            self.value(from..self.cur);
        }
        match self.names.is_empty() {
            true => Ok(()),
            false => self.fail("unexpected END-OF-INPUT"),
        }
    }

    fn markup(&mut self) -> Parsed {
        let (mut question, mut exclam) = (false, false);
        match self.scan() {
            (Lex::Comment, _) => return Ok(()),
            (Lex::CdataUnterminated, _) => return self.fail("unexpected END-OF-INPUT"),
            (Lex::Cdata, a) => {
                self.value(a.start + 9..a.end - 3);
                return Ok(());
            }
            _ => {}
        }
        let (mut lex, mut a) = self.scan();
        if lex == Lex::Sign(b'/') {
            (lex, a) = self.scan();
            if lex != Lex::Ident {
                return self.unexpected(lex, "ident");
            }
            self.leave(Some(a))?;
            lex = self.scan().0;
            return self.close(lex, false, false);
        }
        if let Lex::Sign(sign @ (b'!' | b'?')) = lex {
            (exclam, question) = (sign == b'!', sign == b'?');
            (lex, a) = self.scan();
        }
        if lex != Lex::Ident {
            return self.unexpected(lex, "ident or '/'");
        }
        self.enter(NodeType::Tag, a)?;
        loop {
            (lex, a) = self.scan();
            if lex != Lex::Ident && !(lex == Lex::String && exclam) {
                break;
            }
            lex = self.scan().0;
            match lex {
                Lex::Sign(b'=') => {
                    let (found, b) = self.scan();
                    if !matches!(found, Lex::Ident | Lex::String) {
                        return self.unexpected(found, "ident or string");
                    }
                    self.enter(NodeType::Attr, a.clone())?;
                    self.value(b);
                    self.leave(Some(a))?;
                }
                Lex::Ident => {
                    self.enter(NodeType::Attr, a.clone())?;
                    self.leave(Some(a))?;
                }
                Lex::String if exclam => {}
                _ => break,
            }
        }
        if lex == Lex::Sign(b'/') {
            if question {
                let slash_end = self.cur;
                lex = self.scan().0;
                if lex != Lex::Sign(b'?') {
                    self.cur = slash_end;
                    return self.unexpected(Lex::Sign(b'/'), "'?'");
                }
            } else if exclam {
                return self.unexpected(lex, "'>'");
            } else {
                self.leave(None)?;
                lex = self.scan().0;
            }
        }
        self.close(lex, question, exclam)
    }

    /// The label `gt`
    fn close(&mut self, mut lex: Lex, question: bool, exclam: bool) -> Parsed {
        if question {
            if lex != Lex::Sign(b'?') {
                return self.unexpected(lex, "'?'");
            }
            self.leave(None)?;
            lex = self.scan().0;
        }
        if exclam {
            self.leave(None)?;
        }
        match lex {
            Lex::Sign(b'>') => Ok(()),
            _ => self.unexpected(lex, "'>'"),
        }
    }
}
