// Copyright (c) 2007, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/innobase/fts/fts0ast.cc, fts0pars.y, fts0blex.l, fts0tlex.l, fts0plugin.cc (fts_parse_by_parser).
//! What a search asks for, as a tree, and the parser of the query.

use std::sync::atomic::Ordering::Relaxed;

use strings::CharsetInfo;

use crate::fts0fts::*;
use crate::fts0plugin::*;
use crate::fts0types::*;

/// `fts_ast_oper_t`
#[derive(Clone, Copy, PartialEq, Eq, Default, Debug)]
pub enum fts_ast_oper_t {
    #[default]
    FTS_NONE,
    FTS_IGNORE,
    FTS_EXIST,
    FTS_NEGATE,
    FTS_INCR_RATING,
    FTS_DECR_RATING,
    FTS_IGNORE_SKIP,
    FTS_EXIST_SKIP,
}
use fts_ast_oper_t::*;

/// `fts_ast_node_t`: its place in `fts_ast_t::nodes`
pub type node_id = usize;

#[derive(Clone, PartialEq, Eq, Debug)]
pub enum fts_ast_kind {
    OPER,
    TERM(Vec<u8>, bool),
    /// A phrase, and how far apart its words may be
    TEXT(Vec<u8>, Option<u64>),
    PARSER_PHRASE_LIST(Vec<node_id>),
    LIST(Vec<node_id>),
    SUBEXP_LIST(Vec<node_id>),
}
use fts_ast_kind::*;

#[derive(Clone, Debug)]
pub struct fts_ast_node_t {
    pub kind: fts_ast_kind,
    pub oper: fts_ast_oper_t,
    visited: bool,
}

/// `fts_ast_state_t`
#[derive(Default, Debug)]
pub struct fts_ast_t {
    pub nodes: Vec<fts_ast_node_t>,
}

impl fts_ast_t {
    fn new_node(&mut self, kind: fts_ast_kind, oper: fts_ast_oper_t) -> node_id {
        self.nodes.push(fts_ast_node_t {
            kind,
            oper,
            visited: false,
        });
        self.nodes.len() - 1
    }

    fn list(&mut self, first: Option<node_id>) -> node_id {
        self.new_node(LIST(first.into_iter().collect()), FTS_NONE)
    }

    /// `fts_ast_add_node`
    fn add(&mut self, list: node_id, node: Option<node_id>) {
        if let (Some(node), LIST(l) | SUBEXP_LIST(l) | PARSER_PHRASE_LIST(l)) = (node, &mut self.nodes[list].kind) {
            l.push(node);
        }
    }

    /// `fts_ast_create_node_term`: what stands between spaces may be more than one word.
    fn term(&mut self, cs: &CharsetInfo, text: &[u8]) -> Option<node_id> {
        let (mut first, mut list) = (None, None);
        let mut at = 0;
        while at < text.len() {
            let (read, t) = innobase_mysql_fts_get_token(cs, &text[at..]);
            if read == 0 {
                break;
            }
            let word = &text[at + t.start..at + t.start + t.len];
            at += read;
            let too_short = first.is_some() && t.n_char < fts_min_token_size.load(Relaxed);
            if t.n_char == 0 || too_short || t.n_char > fts_max_token_size.load(Relaxed) {
                continue;
            }
            let node = self.new_node(TERM(word.to_vec(), false), FTS_NONE);
            match first {
                None => first = Some(node),
                Some(_) => {
                    let l = *list.get_or_insert_with(|| self.list(first));
                    self.add(l, Some(node));
                }
            }
        }
        list.or(first)
    }

    /// `fts_ast_term_set_wildcard`
    fn set_wildcard(&mut self, node: Option<node_id>) {
        let Some(mut node) = node else { return };
        if let LIST(l) = &self.nodes[node].kind
            && let Some(&last) = l.last()
        {
            node = last;
        }
        if let TERM(_, wildcard) = &mut self.nodes[node].kind {
            *wildcard = true;
        }
    }

    /// `fts_ast_create_node_text`
    fn text(&mut self, quoted: &[u8]) -> Option<node_id> {
        let text = &quoted[1..quoted.len() - 1];
        (!text.is_empty()).then(|| self.new_node(TEXT(text.to_vec(), None), FTS_NONE))
    }

    /// `fts_ast_node_check_union`: whether every word only adds documents
    pub fn check_union(&self, node: node_id) -> bool {
        let n = &self.nodes[node];
        match &n.kind {
            LIST(l) | SUBEXP_LIST(l) => l.iter().all(|&n| self.check_union(n)),
            PARSER_PHRASE_LIST(_) | TEXT(..) => false,
            OPER => !matches!(n.oper, FTS_IGNORE | FTS_EXIST),
            TERM(..) => true,
        }
    }
}

#[derive(Clone, Copy)]
enum Token<'a> {
    Oper(u8),
    Term(&'a [u8]),
    Numb(&'a [u8]),
    Text(&'a [u8]),
}

/// `fts_lexer`: the one for boolean mode (fts0blex.l), or the other (fts0tlex.l)
struct fts_lexer_t<'a> {
    s: &'a [u8],
    boolean: bool,
}

impl<'a> fts_lexer_t<'a> {
    fn read(&mut self) -> Option<Token<'a>> {
        loop {
            let c = *self.s.first()?;
            let s = self.s;
            let until = |f: &dyn Fn(u8) -> bool| s.iter().position(|&c| f(c)).unwrap_or(s.len());
            let n_term = match self.boolean {
                true => until(&|c| b"\" \n*()+-<>~@%".contains(&c)),
                false => until(&|c| b"\" \n%".contains(&c)),
            };
            let n_space = until(&|c| c != b' ' && c != b'\t');
            let n_digits = until(&|c| !c.is_ascii_digit());
            let n_text = match c {
                b'"' => s[1..]
                    .iter()
                    .position(|&c| matches!(c, b'"' | b'\n'))
                    .filter(|&i| s[i + 1] == b'"')
                    .map_or(0, |i| i + 2),
                _ => 0,
            };
            let is_oper = if self.boolean {
                b"*()+-<>~@".contains(&c)
            } else {
                c == b'*'
            };
            // The longest one, and of two as long the one that the rules have first
            let (n, token) = match () {
                () if n_space > 0 && n_space >= n_term => (n_space, None),
                () if is_oper && n_term <= 1 => (1, Some(Token::Oper(c))),
                () if self.boolean && n_digits > 0 && n_digits == n_term => {
                    (n_digits, Some(Token::Numb(&s[..n_digits])))
                }
                () if n_term > 0 => (n_term, Some(Token::Term(&s[..n_term]))),
                () if n_text > 0 => (n_text, Some(Token::Text(&s[..n_text]))),
                () => (1, None),
            };
            self.s = &s[n..];
            if token.is_some() {
                return token;
            }
        }
    }
}

/// The tables that Bison has made of fts0pars.y, with the names and numbers of fts0pars.cc
mod tables {
    pub const YYFINAL: usize = 3;
    pub const YYNTOKENS: usize = 16;
    pub const YYTERROR: usize = 1;
    pub const YYMAXDEPTH: usize = 10000;
    pub const YYPACT_NINF: i8 = -5;
    pub const YYTNAME: [&str; YYNTOKENS] = [
        "$end",
        "error",
        "$undefined",
        "FTS_OPER",
        "FTS_TEXT",
        "FTS_TERM",
        "FTS_NUMB",
        "'+'",
        "'-'",
        "'~'",
        "'<'",
        "'>'",
        "'('",
        "')'",
        "'*'",
        "'@'",
    ];
    pub const YYR1: [u8; 25] = [
        0, 16, 17, 18, 18, 18, 19, 19, 20, 20, 20, 20, 20, 20, 20, 20, 21, 21, 21, 21, 21, 22, 22, 22, 23,
    ];
    pub const YYR2: [u8; 25] = [
        0, 2, 1, 0, 2, 2, 3, 4, 1, 1, 2, 3, 3, 2, 4, 2, 1, 1, 1, 1, 1, 1, 1, 2, 1,
    ];
    pub const YYDEFACT: [u8; 33] = [
        3, 0, 2, 1, 24, 21, 22, 17, 16, 18, 19, 20, 3, 0, 5, 4, 0, 8, 9, 0, 23, 3, 13, 15, 10, 0, 6, 0, 12, 0, 11, 7,
        14,
    ];
    pub const YYDEFGOTO: [i8; 8] = [-1, 1, 2, 14, 15, 16, 17, 18];
    pub const YYPACT: [i8; 33] = [
        -5, 38, 18, -5, -5, -5, -5, -5, -5, -5, -5, -5, -5, 31, -5, -5, 29, 30, 32, -4, -5, -5, 34, 35, -5, 40, -5, 7,
        -5, 43, -5, -5, -5,
    ];
    pub const YYPGOTO: [i8; 8] = [-5, -5, 19, -5, -5, -5, 26, 36];
    pub const YYTABLE: [u8; 53] = [
        4, 5, 6, 7, 8, 9, 10, 11, 12, 26, 13, 4, 5, 6, 7, 8, 9, 10, 11, 12, 31, 13, 4, 5, 6, 7, 8, 9, 10, 11, 12, 19,
        13, 4, 5, 6, 5, 6, 3, 20, 27, 21, 22, 13, 24, 13, 30, 25, 28, 32, 29, 0, 23,
    ];
    pub const YYCHECK: [i8; 53] = [
        4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 4, 5, 6, 7, 8, 9, 10, 11, 12, 12,
        14, 4, 5, 6, 5, 6, 0, 13, 21, 12, 16, 14, 14, 14, 6, 15, 14, 6, 15, -1, 16,
    ];
}
use tables::*;

/// What `yytable` has for `symbol` in a state or after one
fn yytable(of: i8, symbol: usize, check: usize) -> Option<usize> {
    let at = usize::try_from(isize::from(of) + symbol as isize).ok()?;
    (YYCHECK.get(at).copied() == i8::try_from(check).ok()).then(|| YYTABLE[at].into())
}

/// `yytranslate`, and for no token the end
fn yytranslate(token: Option<&Token>) -> usize {
    match token {
        None => 0,
        Some(Token::Text(_)) => 4,
        Some(Token::Term(_)) => 5,
        Some(Token::Numb(_)) => 6,
        Some(Token::Oper(c)) => b"+-~<>()*@".iter().position(|o| o == c).map_or(2, |i| i + 7),
    }
}

/// `yysyntax_error`
fn yysyntax_error(state: usize, token: usize) -> String {
    let pact = YYPACT[state];
    let is_expected = |&t: &usize| t != YYTERROR && yytable(pact, t, t).is_some();
    let expected: Vec<&str> = (0..YYNTOKENS).filter(is_expected).map(|t| YYTNAME[t]).collect();
    let text = format!("syntax error, unexpected {}", YYTNAME[token]);
    if pact == YYPACT_NINF || expected.is_empty() || expected.len() > 4 {
        return text;
    }
    text + ", expecting " + &expected.join(" or ")
}

/// A symbol on the stack of the parser
#[derive(Clone, Copy)]
enum YYSTYPE<'a> {
    Node(Option<node_id>),
    Token(Option<Token<'a>>),
}

impl<'a> YYSTYPE<'a> {
    fn node(self) -> Option<node_id> {
        match self {
            YYSTYPE::Node(n) => n,
            YYSTYPE::Token(_) => None,
        }
    }

    fn token(self) -> &'a [u8] {
        match self {
            YYSTYPE::Token(Some(Token::Text(t) | Token::Term(t) | Token::Numb(t))) => t,
            _ => b"",
        }
    }
}

impl fts_ast_t {
    /// What the grammar does with the symbols `v` of a rule
    fn reduce(&mut self, rule: usize, cs: &CharsetInfo, v: &[YYSTYPE]) -> Option<node_id> {
        let n = |i: usize| v[i - 1].node();
        let under_prefix = |ast: &mut Self, node| {
            let list = ast.list(n(1));
            ast.add(list, node);
            Some(list)
        };
        match rule {
            2 | 8 | 9 => n(1),
            4 | 5 => match n(1) {
                Some(list) => {
                    self.add(list, n(2));
                    Some(list)
                }
                None if rule == 5 && n(2).is_none() => None,
                None => Some(self.list(n(2))),
            },
            6 => n(2).map(|l| self.new_node(SUBEXP_LIST(vec![l]), FTS_NONE)),
            7 => {
                let sub = n(3).map(|l| self.new_node(SUBEXP_LIST(vec![l]), FTS_NONE));
                under_prefix(self, sub)
            }
            10 => {
                self.set_wildcard(n(1));
                n(1)
            }
            11 => {
                self.set_distance(n(1), v[2].token());
                n(1)
            }
            12 => {
                self.set_wildcard(n(2));
                under_prefix(self, n(2))
            }
            13 | 15 => under_prefix(self, n(2)),
            14 => {
                self.set_distance(n(2), v[3].token());
                under_prefix(self, n(2))
            }
            16 => Some(self.new_node(OPER, FTS_IGNORE)),
            17 => Some(self.new_node(OPER, FTS_EXIST)),
            18 => Some(self.new_node(OPER, FTS_NEGATE)),
            19 => Some(self.new_node(OPER, FTS_DECR_RATING)),
            20 => Some(self.new_node(OPER, FTS_INCR_RATING)),
            21 | 22 => self.term(cs, v[0].token()),
            23 => n(2),
            24 => self.text(v[0].token()),
            _ => None,
        }
    }

    /// `fts_ast_text_set_distance`
    fn set_distance(&mut self, node: Option<node_id>, digits: &[u8]) {
        let digit = |a: u64, c: &u8| a.saturating_mul(10).saturating_add(u64::from(c - b'0'));
        if let Some(TEXT(_, distance)) = node.map(|i| &mut self.nodes[i].kind) {
            *distance = Some(digits.iter().fold(0, digit));
        }
    }
}

/// `fts_parse`: the tree of a query and its root, if there is something to look for. An error is the text of `ER_PARSE_ERROR`.
pub fn fts_parse(cs: &CharsetInfo, query: &[u8], boolean: bool) -> Result<Option<(fts_ast_t, node_id)>, String> {
    let (mut ast, mut lexer) = (fts_ast_t::default(), fts_lexer_t { s: query, boolean });
    let (mut states, mut values) = (vec![0usize], vec![YYSTYPE::Node(None)]);
    let mut lookahead = None;
    loop {
        let state = states[states.len() - 1];
        if state == YYFINAL {
            // Below the end of the text lies the whole query.
            let root = values[values.len() - 2].node();
            return Ok(root.map(|root| (ast, root)));
        }
        if states.len() >= YYMAXDEPTH {
            return Err("memory exhausted".into());
        }
        let pact = YYPACT[state];
        if pact != YYPACT_NINF {
            let token = *lookahead.get_or_insert_with(|| lexer.read());
            let number = yytranslate(token.as_ref());
            if let Some(next) = yytable(pact, number, number) {
                lookahead = None;
                states.push(next);
                values.push(YYSTYPE::Token(token));
                continue;
            }
            if YYDEFACT[state] == 0 {
                return Err(yysyntax_error(state, number));
            }
        }
        let rule = usize::from(YYDEFACT[state]);
        let rest = states.len() - usize::from(YYR2[rule]);
        let node = ast.reduce(rule, cs, &values[rest..]);
        states.truncate(rest);
        values.truncate(rest);
        let (below, symbol) = (states[rest - 1], usize::from(YYR1[rule]) - YYNTOKENS);
        let next = yytable(YYPGOTO[symbol], below, below);
        states.push(next.unwrap_or(YYDEFGOTO[symbol] as usize));
        values.push(YYSTYPE::Node(node));
    }
}

/// `fts_parse_by_parser`: the same for an index with a parser of its own
pub fn fts_parse_by_parser(
    parser: fts_parser_t,
    cs: &CharsetInfo,
    query: &[u8],
    boolean: bool,
) -> Option<(fts_ast_t, node_id)> {
    let mut ast = fts_ast_t::default();
    let root = ast.list(None);
    // The lists that are open, with whether the one goes that is around it, too
    let mut open: Vec<(node_id, bool)> = vec![(root, false)];
    let mode = if boolean {
        ftparser_mode::FULL_BOOLEAN_INFO
    } else {
        ftparser_mode::SIMPLE
    };
    // `fts_query_add_word_for_parser`
    let refused = fts_parser_parse(parser, cs, query, mode, &mut |word, info| {
        let Some(&(cur, _)) = open.last() else { return true };
        let in_phrase = matches!(ast.nodes[cur].kind, PARSER_PHRASE_LIST(_));
        let oper = match () {
            () if info.yesno > 0 => Some(FTS_EXIST),
            () if info.yesno < 0 => Some(FTS_IGNORE),
            () if info.weight_adjust > 0 => Some(FTS_INCR_RATING),
            () if info.weight_adjust < 0 => Some(FTS_DECR_RATING),
            () if info.wasign => Some(FTS_NEGATE),
            _ => None,
        };
        let under_oper = |ast: &mut fts_ast_t, oper: fts_ast_oper_t| {
            let o = ast.new_node(OPER, oper);
            let list = ast.list(Some(o));
            ast.add(cur, Some(list));
            list
        };
        match info.typ {
            ft_token_type::WORD => {
                // `fts_ast_create_node_term_for_parser`
                let fits = !word.is_empty()
                    && word.len() <= FTS_MAX_WORD_LEN
                    && word[0] != b'%'
                    && word[word.len() - 1] != b'%';
                let term = fits.then(|| ast.new_node(TERM(word.to_vec(), info.trunc), FTS_NONE));
                match oper.filter(|_| !in_phrase) {
                    Some(oper) => {
                        let list = under_oper(&mut ast, oper);
                        ast.add(list, term);
                    }
                    None => ast.add(cur, term),
                }
            }
            ft_token_type::LEFT_PAREN => {
                if in_phrase {
                    return true;
                }
                let around = oper.map_or(cur, |oper| under_oper(&mut ast, oper));
                let kind = if info.quot {
                    PARSER_PHRASE_LIST(Vec::new())
                } else {
                    SUBEXP_LIST(Vec::new())
                };
                let node = ast.new_node(kind, FTS_NONE);
                ast.add(around, Some(node));
                open.push((node, oper.is_some()));
            }
            ft_token_type::RIGHT_PAREN => {
                info.quot = false;
                if open.len() == 1 {
                    return true;
                }
                open.pop();
            }
            ft_token_type::EOF => {}
        }
        false
    });
    (!refused && open.len() == 1).then_some((ast, root))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Pass {
    First,
    Exist,
    Ignore,
}

/// Who walks a tree: `fts_query_visitor`, and the tree that it walks
pub trait fts_ast_visitor {
    type Error;
    fn ast(&mut self) -> &mut fts_ast_t;
    fn visit(&mut self, oper: fts_ast_oper_t, node: node_id) -> Result<(), Self::Error>;
    fn check_interrupted(&mut self) -> Result<(), Self::Error>;
}

/// `fts_ast_visit`: first the words that add documents, then those that have to be there, and last those that must not.
pub fn fts_ast_visit<V: fts_ast_visitor>(
    mut oper: fts_ast_oper_t,
    list: node_id,
    v: &mut V,
    has_ignore: &mut bool,
) -> Result<(), V::Error> {
    let (LIST(nodes) | SUBEXP_LIST(nodes)) = v.ast().nodes[list].kind.clone() else {
        return Ok(());
    };
    let pass = match oper {
        FTS_EXIST_SKIP => Pass::Exist,
        FTS_IGNORE_SKIP => Pass::Ignore,
        _ => Pass::First,
    };
    let (mut will_be_ignored, mut revisit) = (false, false);
    for &n in &nodes {
        match v.ast().nodes[n].kind {
            LIST(_) => {
                if pass != Pass::First {
                    continue;
                }
                fts_ast_visit(oper, n, v, &mut will_be_ignored)?;
                if will_be_ignored {
                    revisit = true;
                    v.ast().nodes[n].oper = oper;
                }
            }
            OPER => {
                let o = &mut v.ast().nodes[n].oper;
                oper = *o;
                match oper {
                    FTS_EXIST => *o = FTS_EXIST_SKIP,
                    FTS_IGNORE => *o = FTS_IGNORE_SKIP,
                    _ => (),
                }
            }
            _ => {
                if v.ast().nodes[n].visited {
                    continue;
                }
                let as_oper = match (oper, pass) {
                    (FTS_EXIST | FTS_IGNORE, _) => {
                        *has_ignore = true;
                        continue;
                    }
                    (FTS_EXIST_SKIP, Pass::Exist) => FTS_EXIST,
                    (FTS_IGNORE_SKIP, Pass::Ignore) => FTS_IGNORE,
                    (_, Pass::First) => oper,
                    _ => continue,
                };
                let done = v.visit(as_oper, n);
                v.ast().nodes[n].visited = true;
                done?;
            }
        }
    }
    v.check_interrupted()?;
    if revisit {
        let is_list = |v: &mut V, n: node_id| matches!(v.ast().nodes[n].kind, LIST(_));
        for &n in &nodes {
            if is_list(v, n) && v.ast().nodes[n].oper != FTS_IGNORE {
                fts_ast_visit(FTS_EXIST_SKIP, n, v, &mut will_be_ignored)?;
            }
        }
        for &n in &nodes {
            if is_list(v, n) {
                fts_ast_visit(FTS_IGNORE_SKIP, n, v, &mut will_be_ignored)?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn show(ast: &fts_ast_t, n: node_id) -> String {
        let all = |l: &[node_id]| l.iter().map(|&n| show(ast, n)).collect::<Vec<_>>().join(" ");
        match &ast.nodes[n].kind {
            OPER => format!("{:?}", ast.nodes[n].oper).split_off(4),
            TERM(t, w) => String::from_utf8_lossy(t).into_owned() + if *w { "*" } else { "" },
            TEXT(t, d) => format!("{:?}@{d:?}", String::from_utf8_lossy(t)),
            LIST(l) => format!("[{}]", all(l)),
            SUBEXP_LIST(l) => format!("({})", all(l)),
            PARSER_PHRASE_LIST(l) => format!("<{}>", all(l)),
        }
    }

    #[test]
    fn queries() {
        let cs = strings::find_by_name(b"utf8mb4_0900_ai_ci").unwrap();
        let parse = |q: &str, b| match fts_parse(cs, q.as_bytes(), b) {
            Ok(tree) => tree.map_or("-".into(), |(a, r)| show(&a, r)),
            Err(text) => text,
        };
        assert_eq!(
            parse("+apple -(banana >pie*) 12", true),
            "[[EXIST apple] [IGNORE ([banana [INCR_RATING pie*]])] 12]"
        );
        assert_eq!(parse("\"a b\"@8 x.yzz", true), "[\"a b\"@Some(8) [x yzz]]");
        assert_eq!(parse("+", true), "syntax error, unexpected $end");
        assert_eq!(parse("+(mysql", true), "syntax error, unexpected $end");
        assert_eq!(parse("mysql)", true), "syntax error, unexpected ')', expecting $end");
        assert_eq!(parse("++mysql", true), "syntax error, unexpected '+'");
        assert_eq!(
            parse("\"a\"@b", true),
            "syntax error, unexpected FTS_TERM, expecting FTS_NUMB"
        );
        assert_eq!(parse("()", true), "-");
        assert_eq!(
            parse("+one \"two\" *", false),
            "syntax error, unexpected $end, expecting FTS_TERM or FTS_NUMB or '*'"
        );
        assert_eq!(parse("+one (two)", false), "[one two]");
        let ngram = |q: &str| {
            fts_parse_by_parser(fts_parser_t::Ngram, cs, q.as_bytes(), true).map_or("-".into(), |(a, r)| show(&a, r))
        };
        assert_eq!(ngram("+abc d* (ef)"), "[[EXIST <ab bc>] d* (<ef>)]");
        assert_eq!(ngram("(ef"), "-");
    }
}
