//! Reads a grammar file: declarations, rules, actions.

use std::collections::HashMap;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Assoc {
    Left,
    Right,
    /// `%nonassoc`
    Neither,
    /// `%precedence`: a level without associativity
    Precedence,
}

pub struct Symbol {
    pub name: String,
    /// What the scanner returns for it (tokens only).
    pub number: Option<u32>,
    /// What stands in `<...>`: the type of its value.
    pub tag: Option<String>,
    pub prec: Option<(u32, Assoc)>,
    is_token: bool,
    is_lhs: bool,
}

pub struct Rule {
    pub lhs: usize,
    pub rhs: Vec<usize>,
    /// The symbol that gives the rule its precedence.
    pub prec: Option<usize>,
    pub action: Option<String>,
    /// For an action in the middle of a rule: how many symbols of that rule stand before it.
    pub midrule: Option<Vec<usize>>,
    pub line: usize,
}

/// Symbols are numbered as Bison does: the tokens first (`$end`, `error`, `$undefined`, then in order of appearance).
pub struct Grammar {
    pub symbols: Vec<Symbol>,
    pub ntokens: usize,
    pub rules: Vec<Rule>,
    pub expect: usize,
    pub prologue: String,
    pub params: Vec<String>,
}

pub const END: usize = 0;
pub const ERROR: usize = 1;
pub const UNDEFINED: usize = 2;

#[derive(Debug, PartialEq, Clone)]
enum Tok {
    Id(String),
    Char(String),
    Str,
    Num(u32),
    Tag(String),
    Directive(String),
    Braces(String),
    Prologue(String),
    Colon,
    Semi,
    Bar,
    Section,
    Eof,
}

struct Lexer<'a> {
    text: &'a [u8],
    pos: usize,
    line: usize,
}

impl Lexer<'_> {
    fn fail(&self, what: &str) -> ! {
        panic!("grammar line {}: {what}", self.line)
    }

    fn peek(&self, ahead: usize) -> u8 {
        self.text.get(self.pos + ahead).copied().unwrap_or(0)
    }

    fn bump(&mut self) -> u8 {
        let c = self.peek(0);
        self.pos += 1;
        if c == b'\n' {
            self.line += 1;
        }
        c
    }

    fn slice(&self, from: usize, to: usize) -> String {
        String::from_utf8_lossy(&self.text[from..to]).into_owned()
    }

    /// Skips a comment, or says that there is none.
    fn comment(&mut self) -> bool {
        match (self.peek(0), self.peek(1)) {
            (b'/', b'*') => {
                self.pos += 2;
                while !(self.peek(0) == b'*' && self.peek(1) == b'/') {
                    if self.pos >= self.text.len() {
                        self.fail("comment without an end");
                    }
                    self.bump();
                }
                self.pos += 2;
                true
            }
            (b'/', b'/') => {
                while self.pos < self.text.len() && self.peek(0) != b'\n' {
                    self.pos += 1;
                }
                true
            }
            _ => false,
        }
    }

    fn string(&mut self) {
        self.bump();
        while self.peek(0) != b'"' {
            if self.pos >= self.text.len() {
                self.fail("string without an end");
            }
            if self.bump() == b'\\' {
                self.bump();
            }
        }
        self.bump();
    }

    /// A quote in C++ or Rust: a character, or the start of a lifetime.
    fn quote(&mut self) {
        self.bump();
        if self.peek(0) == b'\\' {
            self.pos += 2;
            while self.bump() != b'\'' {}
        } else if self.peek(1) == b'\'' {
            self.bump();
            self.bump();
        }
    }

    /// The text between braces, with what may hide a brace taken into account.
    fn braces(&mut self) -> String {
        let start = self.pos + 1;
        let mut depth = 0;
        loop {
            if self.pos >= self.text.len() {
                self.fail("brace without an end");
            }
            if self.comment() {
                continue;
            }
            match self.peek(0) {
                b'"' => self.string(),
                b'\'' => self.quote(),
                b'{' => {
                    depth += 1;
                    self.pos += 1;
                }
                b'}' => {
                    depth -= 1;
                    self.pos += 1;
                    if depth == 0 {
                        return self.slice(start, self.pos - 1);
                    }
                }
                _ => {
                    self.bump();
                }
            }
        }
    }

    fn next(&mut self) -> Tok {
        while self.peek(0).is_ascii_whitespace() || self.comment() {
            if self.peek(0).is_ascii_whitespace() {
                self.bump();
            }
        }
        if self.pos >= self.text.len() {
            return Tok::Eof;
        }
        let start = self.pos;
        let word = |c: u8| c.is_ascii_alphanumeric() || c == b'_' || c == b'.';
        match self.peek(0) {
            b'%' => match self.peek(1) {
                b'%' => {
                    self.pos += 2;
                    Tok::Section
                }
                b'{' => {
                    self.pos += 2;
                    let start = self.pos;
                    while !(self.peek(0) == b'%' && self.peek(1) == b'}') {
                        if self.pos >= self.text.len() {
                            self.fail("prologue without an end");
                        }
                        self.bump();
                    }
                    self.pos += 2;
                    Tok::Prologue(self.slice(start, self.pos - 2))
                }
                _ => {
                    self.pos += 1;
                    while word(self.peek(0)) || self.peek(0) == b'-' {
                        self.pos += 1;
                    }
                    Tok::Directive(self.slice(start + 1, self.pos))
                }
            },
            b'<' => {
                let mut depth = 0;
                loop {
                    match self.bump() {
                        b'<' => depth += 1,
                        b'>' => depth -= 1,
                        0 | b'\n' => self.fail("tag without an end"),
                        _ => {}
                    }
                    if depth == 0 {
                        return Tok::Tag(self.slice(start + 1, self.pos - 1));
                    }
                }
            }
            b'\'' => {
                self.quote();
                Tok::Char(self.slice(start, self.pos))
            }
            b'"' => {
                self.string();
                Tok::Str
            }
            b'{' => Tok::Braces(self.braces()),
            b':' => {
                self.pos += 1;
                Tok::Colon
            }
            b';' => {
                self.pos += 1;
                Tok::Semi
            }
            b'|' => {
                self.pos += 1;
                Tok::Bar
            }
            c if c.is_ascii_digit() => {
                while self.peek(0).is_ascii_digit() {
                    self.pos += 1;
                }
                Tok::Num(self.slice(start, self.pos).parse().unwrap())
            }
            c if word(c) => {
                while word(self.peek(0)) {
                    self.pos += 1;
                }
                Tok::Id(self.slice(start, self.pos))
            }
            c => self.fail(&format!("unexpected character {:?}", c as char)),
        }
    }
}

/// `'x'` as a number.
fn char_code(literal: &str) -> u32 {
    let inner = &literal[1..literal.len() - 1];
    match inner {
        "\\n" => 10,
        "\\t" => 9,
        "\\\\" => 92,
        "\\'" => 39,
        _ => inner.chars().next().unwrap() as u32,
    }
}

struct Reader<'a> {
    lexer: Lexer<'a>,
    tok: Tok,
    /// Where `tok` begins.
    line: usize,
    symbols: Vec<Symbol>,
    names: HashMap<String, usize>,
    prec_level: u32,
}

impl Reader<'_> {
    fn advance(&mut self) -> Tok {
        let next = self.lexer.next();
        self.line = self.lexer.line;
        std::mem::replace(&mut self.tok, next)
    }

    fn symbol(&mut self, name: &str) -> usize {
        if let Some(&s) = self.names.get(name) {
            return s;
        }
        let s = self.symbols.len();
        let is_token = name.starts_with('\'');
        self.symbols.push(Symbol {
            name: name.to_owned(),
            number: is_token.then(|| char_code(name)),
            tag: None,
            prec: None,
            is_token,
            is_lhs: false,
        });
        self.names.insert(name.to_owned(), s);
        s
    }

    /// The symbols after a declaration, each with the tag that is in force and its number, if it has one.
    fn declare(&mut self, mut each: impl FnMut(&mut Symbol)) {
        let mut tag = None;
        loop {
            match self.advance() {
                Tok::Tag(t) => tag = Some(t),
                Tok::Id(name) | Tok::Char(name) => {
                    let s = self.symbol(&name);
                    let symbol = &mut self.symbols[s];
                    if tag.is_some() {
                        symbol.tag.clone_from(&tag);
                    }
                    each(symbol);
                    if let Tok::Num(n) = self.tok {
                        symbol.number = Some(n);
                        self.advance();
                    }
                }
                Tok::Str | Tok::Semi => {}
                other => self.lexer.fail(&format!("unexpected {other:?} in a declaration")),
            }
            if !matches!(self.tok, Tok::Tag(_) | Tok::Id(_) | Tok::Char(_) | Tok::Str | Tok::Semi) {
                return;
            }
        }
    }
}

impl Grammar {
    pub fn read(text: &str) -> Grammar {
        let lexer = Lexer {
            text: text.as_bytes(),
            pos: 0,
            line: 1,
        };
        let mut r = Reader {
            lexer,
            tok: Tok::Eof,
            line: 1,
            symbols: Vec::new(),
            names: HashMap::new(),
            prec_level: 0,
        };
        for (name, number) in [("$end", 0), ("error", 256), ("$undefined", 257)] {
            let s = r.symbol(name);
            r.symbols[s].number = Some(number);
            r.symbols[s].is_token = true;
        }
        r.symbol("$accept");

        let (mut expect, mut start, mut prologue, mut params) = (0, None, String::new(), Vec::new());
        r.advance();
        loop {
            match r.advance() {
                Tok::Section => break,
                Tok::Prologue(text) => prologue.push_str(&text),
                Tok::Semi => {}
                Tok::Directive(d) => match d.as_str() {
                    "token" => r.declare(|s| s.is_token = true),
                    "type" | "nterm" => r.declare(|_| {}),
                    "left" | "right" | "nonassoc" | "precedence" => {
                        r.prec_level += 1;
                        let assoc = match d.as_str() {
                            "left" => Assoc::Left,
                            "right" => Assoc::Right,
                            "nonassoc" => Assoc::Neither,
                            _ => Assoc::Precedence,
                        };
                        let level = r.prec_level;
                        r.declare(|s| {
                            s.is_token = true;
                            s.prec = Some((level, assoc));
                        });
                    }
                    "start" => match r.advance() {
                        Tok::Id(name) => start = Some(name),
                        _ => r.lexer.fail("%start wants a name"),
                    },
                    "expect" => match r.advance() {
                        Tok::Num(n) => expect = n as usize,
                        _ => r.lexer.fail("%expect wants a number"),
                    },
                    "parse-param" => {
                        while let Tok::Braces(text) = &r.tok {
                            params.push(text.trim().to_owned());
                            r.advance();
                        }
                    }
                    // How the C program looks: nothing to us.
                    "define" | "lex-param" => {
                        while matches!(r.tok, Tok::Id(_) | Tok::Braces(_) | Tok::Str) {
                            r.advance();
                        }
                    }
                    other => r.lexer.fail(&format!("unknown directive %{other}")),
                },
                other => r.lexer.fail(&format!("unexpected {other:?}")),
            }
        }
        let mut rules = vec![Rule {
            lhs: 3,
            rhs: vec![],
            prec: None,
            action: None,
            midrule: None,
            line: 0,
        }];
        read_rules(&mut r, &mut rules);
        let start = start.map_or(rules[1].lhs, |name| r.symbol(&name));
        rules[0].rhs = vec![start, END];
        finish(r.symbols, rules, expect, prologue, params)
    }
}

fn read_rules(r: &mut Reader, rules: &mut Vec<Rule>) {
    let mut midrules = 0;
    loop {
        let name = match r.advance() {
            Tok::Id(name) => name,
            Tok::Eof | Tok::Section => return,
            Tok::Semi => continue,
            other => r.lexer.fail(&format!("unexpected {other:?} where a rule begins")),
        };
        if r.advance() != Tok::Colon {
            r.lexer.fail(&format!("no colon after {name}"));
        }
        let lhs = r.symbol(&name);
        r.symbols[lhs].is_lhs = true;
        // One alternative after the other.
        loop {
            let at = rules.len();
            let line = r.line;
            rules.push(Rule {
                lhs,
                rhs: vec![],
                prec: None,
                action: None,
                midrule: None,
                line,
            });
            let (mut rhs, mut prec, mut action) = (Vec::new(), None, None);
            // Bison puts the rule of an action in the middle of a rule before that rule.
            let mut before = Vec::new();
            loop {
                // `name:` begins the next rule where a semicolon was left out.
                if matches!(r.tok, Tok::Id(_)) && next_is_colon(&r.lexer) {
                    break;
                }
                let is_symbol = matches!(r.tok, Tok::Id(_) | Tok::Char(_));
                if (is_symbol || matches!(r.tok, Tok::Braces(_)))
                    && let Some((text, line)) = action.take()
                {
                    midrules += 1;
                    let mid = r.symbol(&format!("$@{midrules}"));
                    r.symbols[mid].is_lhs = true;
                    before.push(Rule {
                        lhs: mid,
                        rhs: vec![],
                        prec: None,
                        action: Some(text),
                        midrule: Some(rhs.clone()),
                        line,
                    });
                    rhs.push(mid);
                }
                let line = r.line;
                match &r.tok {
                    Tok::Id(_) | Tok::Char(_) => {
                        let (Tok::Id(name) | Tok::Char(name)) = r.advance() else {
                            unreachable!()
                        };
                        let s = r.symbol(&name);
                        rhs.push(s);
                    }
                    Tok::Braces(_) => {
                        let Tok::Braces(text) = r.advance() else { unreachable!() };
                        action = Some((text, line));
                    }
                    Tok::Tag(_) => {
                        // `<type>{ ... }`: the type of the value of an action in the middle.
                        r.lexer.fail("typed mid-rule actions are not supported");
                    }
                    Tok::Directive(d) if d == "empty" => {
                        r.advance();
                    }
                    Tok::Directive(d) if d == "prec" => {
                        r.advance();
                        let (Tok::Id(name) | Tok::Char(name)) = r.advance() else {
                            r.lexer.fail("%prec wants a symbol")
                        };
                        prec = Some(r.symbol(&name));
                    }
                    _ => break,
                }
            }
            let rule = &mut rules[at];
            rule.rhs = rhs;
            rule.prec = prec;
            rule.action = action.map(|(text, _)| text);
            let moved = before.len();
            rules.splice(at..at, before);
            debug_assert_eq!(rules.len(), at + moved + 1);
            match &r.tok {
                Tok::Bar => {
                    r.advance();
                }
                Tok::Semi => {
                    r.advance();
                    break;
                }
                _ => break,
            }
        }
    }
}

fn next_is_colon(lexer: &Lexer) -> bool {
    let mut ahead = Lexer {
        text: lexer.text,
        pos: lexer.pos,
        line: lexer.line,
    };
    ahead.next() == Tok::Colon
}

/// Numbers the symbols for good, checks them, and gives every rule its precedence.
fn finish(symbols: Vec<Symbol>, mut rules: Vec<Rule>, expect: usize, prologue: String, params: Vec<String>) -> Grammar {
    for s in &symbols {
        assert!(!(s.is_token && s.is_lhs), "{} is a token and has rules", s.name);
        assert!(
            s.is_token || s.is_lhs || s.name == "$accept",
            "{} is no token and has no rules",
            s.name
        );
    }
    let mut order: Vec<usize> = (0..symbols.len()).filter(|&s| symbols[s].is_token).collect();
    let ntokens = order.len();
    order.extend((0..symbols.len()).filter(|&s| !symbols[s].is_token));
    let mut place = vec![0; symbols.len()];
    for (new, &old) in order.iter().enumerate() {
        place[old] = new;
    }
    let mut slots: Vec<Option<Symbol>> = symbols.into_iter().map(Some).collect();
    let mut symbols: Vec<Symbol> = order.iter().map(|&old| slots[old].take().unwrap()).collect();
    // A token without a number gets the next one above 257.
    let mut next = 258;
    let used: std::collections::HashSet<u32> = symbols.iter().filter_map(|s| s.number).collect();
    for s in symbols[..ntokens].iter_mut().filter(|s| s.number.is_none()) {
        while used.contains(&next) {
            next += 1;
        }
        s.number = Some(next);
        next += 1;
    }
    for rule in &mut rules {
        rule.lhs = place[rule.lhs];
        for s in rule
            .rhs
            .iter_mut()
            .chain(rule.prec.iter_mut())
            .chain(rule.midrule.iter_mut().flatten())
        {
            *s = place[*s];
        }
        rule.prec = rule
            .prec
            .or_else(|| rule.rhs.iter().rev().copied().find(|&s| s < ntokens))
            .filter(|&s| symbols[s].prec.is_some());
    }
    Grammar {
        symbols,
        ntokens,
        rules,
        expect,
        prologue,
        params,
    }
}
