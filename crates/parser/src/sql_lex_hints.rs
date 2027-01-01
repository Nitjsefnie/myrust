// Copyright (c) 2015, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/sql_lex_hints.cc and sql/sql_lex_hints.h.

//! The scanner of optimizer hints, which have a grammar of their own (`sql_hints.yy`).

use crate::bison::Stack;
use crate::client_charset::HintChar;
use crate::error::{ErrorArg, Message, Reported};
use crate::lex_string::LexString;
use crate::parse_location::Pos;
use crate::parse_tree_hints::PtHintList;
use crate::sql_hints::{self as y, Value};
use crate::sql_lex::LexInputStream;
use crate::sql_lex_hash::hint_keyword;
use crate::sql_mode::MODE_ANSI_QUOTES;
use errors::*;

/// `Hint_scanner`
pub struct HintScanner<'l, 'a> {
    lip: &'l mut LexInputStream<'a>,
    map: &'static [HintChar; 256],
    is_ansi_quotes: bool,
    lineno: u32,
    /// The text of the statement up to where hints may go: to the end of the comment once that is known.
    text: &'a [u8],
    ptr: usize,
    prev_token: u32,
    /// A hint was read in this comment.
    has_hints: bool,
    /// `raw_yytext`: where the token begins, its quote included.
    raw_yytext: usize,
    /// `yytext`, `yyleng`
    yytext: usize,
    yyleng: usize,
    /// The token's text if it is not a piece of the statement.
    converted: Option<LexString>,
    pub(crate) result: Option<PtHintList>,
}

pub(crate) struct ParsedHints {
    /// `None`: a syntax error, of which there is a warning.
    pub hints: Option<Box<PtHintList>>,
    pub lineno: u32,
    /// Offset of what follows the comment.
    pub end: u32,
}

/// `my_hint_parser_parse` on the comment that begins at `start`. `None`: the comment has no end.
pub(crate) fn parse_hints(lip: &mut LexInputStream<'_>, start: usize) -> Option<ParsedHints> {
    let mut scanner = HintScanner {
        map: &lip.cs.state_maps().hint_map,
        is_ansi_quotes: lip.sql_mode() & MODE_ANSI_QUOTES != 0,
        lineno: lip.yylineno,
        text: lip.text(),
        ptr: start + 3,
        prev_token: 0,
        has_hints: false,
        raw_yytext: start + 3,
        yytext: start + 3,
        yyleng: 0,
        converted: None,
        result: None,
        lip,
    };
    let parsed = Stack::default().parse(
        &y::YYTABLES,
        &mut scanner,
        10000,
        HintScanner::lex,
        y::reduce,
        |scanner: &mut HintScanner, _| {
            scanner.syntax_warning(ER_WARN_OPTIMIZER_HINT_SYNTAX_ERROR);
            Ok::<_, Reported>(())
        },
    );
    parsed.ok()?;
    Some(ParsedHints {
        hints: scanner.result.map(Box::new),
        lineno: scanner.lineno,
        end: scanner.ptr as u32,
    })
}

impl HintScanner<'_, '_> {
    /// `my_hint_parser_lex`
    fn lex(&mut self) -> Result<(u32, Value, Pos), Reported> {
        self.converted = None;
        self.prev_token = self.scan();
        self.add_hint_token_digest();
        let value = match self.prev_token {
            y::HINT_ARG_IDENT
            | y::HINT_ARG_NUMBER
            | y::HINT_ARG_FLOATING_POINT_NUMBER
            | y::HINT_ARG_QB_NAME
            | y::HINT_ARG_TEXT
            | y::HINT_IDENT_OR_NUMBER_WITH_SCALE => Value::VLexString(match self.converted.take() {
                Some(text) => text,
                None => LexString::new(self.token()),
            }),
            y::MAX_EXECUTION_TIME_HINT => Value::VLexString("MAX_EXECUTION_TIME".into()),
            _ => Value::None,
        };
        Ok((self.prev_token, value, Pos::default()))
    }

    fn add_hint_token_digest(&mut self) {
        let is_before_at = self.peek_class() == HintChar::At;
        let Some(mut digest) = self.lip.digest.take() else {
            return;
        };
        let name = self.converted.as_deref().unwrap_or_else(|| self.token());
        digest.add_hint_token(self.prev_token, name, !self.has_hints, is_before_at);
        self.has_hints |= !matches!(self.prev_token, 0 | y::HINT_ERROR | y::HINT_CLOSE);
        self.lip.digest = Some(digest);
    }

    fn token(&self) -> &[u8] {
        &self.text[self.yytext..self.yytext + self.yyleng]
    }

    /// `syntax_warning`: `text` is the message put before "near".
    pub(crate) fn syntax_warning(&mut self, text: u32) {
        let near = self.lip.near(self.raw_yytext, self.text.len());
        self.lip.push_warning(Message::new(
            ER_PARSE_ERROR,
            vec![
                ErrorArg::Text(text),
                ErrorArg::Str(near.into()),
                ErrorArg::Int(self.lineno as i64),
            ],
        ));
    }

    /// `check_resource_group_name_len`
    pub(crate) fn check_resource_group_name_len(&mut self, name: &LexString) -> bool {
        let fits = name.len() <= 64;
        if !fits {
            self.lip
                .push_warning(Message::new(ER_TOO_LONG_IDENT, vec![name.into()]));
        }
        fits
    }

    fn scan(&mut self) -> u32 {
        let mut whitespaces = 0;
        loop {
            self.start_token();
            return match self.peek_class() {
                HintChar::Nl => {
                    self.skip_newline();
                    whitespaces += 1;
                    continue;
                }
                HintChar::Space => {
                    self.skip(1);
                    whitespaces += 1;
                    continue;
                }
                HintChar::Digit => self.scan_number_or_multiplier_or_ident(),
                HintChar::Ident => self.scan_ident_or_keyword(),
                HintChar::Mb => self.scan_ident(),
                quote @ (HintChar::Quote | HintChar::Backquote | HintChar::Doublequote) => self.scan_quoted(quote),
                HintChar::Asterisk if self.peek_class2() == HintChar::Slash => {
                    self.ptr += 2;
                    self.text = &self.text[..self.ptr];
                    y::HINT_CLOSE
                }
                HintChar::At
                    if self.prev_token == b'(' as u32 || (self.prev_token == y::HINT_ARG_IDENT && whitespaces == 0) =>
                {
                    self.scan_query_block_name()
                }
                HintChar::Dot => self.scan_fraction_digits(),
                HintChar::Eof => 0,
                _ => {
                    let c = self.text[self.ptr];
                    self.skip(1);
                    c as u32
                }
            };
        }
    }

    fn scan_quoted(&mut self, quote: HintChar) -> u32 {
        let is_ident = quote == HintChar::Backquote || (self.is_ansi_quotes && quote == HintChar::Doublequote);
        self.skip(1);
        self.adjust_token();
        let mut double_separators = 0;
        loop {
            match self.peek_class() {
                HintChar::Nl => self.skip_newline(),
                HintChar::Mb => {
                    if !self.skip_mb() {
                        return y::HINT_ERROR;
                    }
                }
                HintChar::Asterisk if self.peek_class2() == HintChar::Slash => return y::HINT_ERROR,
                HintChar::Eof => return y::HINT_ERROR,
                class if class == quote => {
                    if self.peek_class2() == quote {
                        self.skip(2);
                        double_separators += 1;
                        continue;
                    }
                    if self.yyleng == 0 {
                        return y::HINT_ERROR;
                    }
                    self.ptr += 1;
                    if double_separators > 0 {
                        // What MySQL converted is overwritten with the text as it came.
                        self.converted = Some(self.compact(quote).into());
                    } else if !self.lip.cs.is_system_charset() {
                        let mut out = Vec::new();
                        self.lip.cs.to_utf8mb3(self.token(), &mut out);
                        self.converted = Some(out.into());
                    }
                    return if is_ident { y::HINT_ARG_IDENT } else { y::HINT_ARG_TEXT };
                }
                _ => self.skip(1),
            }
        }
    }

    /// `compact`: the token with every double quote made one.
    fn compact(&self, quote: HintChar) -> Vec<u8> {
        let text = self.token();
        let mut to = Vec::with_capacity(text.len());
        let mut i = 0;
        while i < text.len() {
            let class = self.map[text[i] as usize];
            let n = match class {
                HintChar::Mb => self.lip.cs.ismbchar(&text[i..]).max(1),
                _ => 1,
            };
            to.extend_from_slice(&text[i..i + n]);
            i += n + (class == quote) as usize;
        }
        to
    }

    fn scan_ident(&mut self) -> u32 {
        loop {
            match self.peek_class() {
                HintChar::Ident | HintChar::Digit => self.skip(1),
                HintChar::Mb => {
                    if !self.skip_mb() {
                        return y::HINT_ERROR;
                    }
                }
                _ => return y::HINT_ARG_IDENT,
            }
        }
    }

    fn scan_multiplier_or_ident(&mut self) -> u32 {
        if !matches!(self.text[self.ptr], b'K' | b'M' | b'G') {
            return self.scan_ident();
        }
        self.skip(1);
        match self.peek_class() {
            HintChar::Ident | HintChar::Digit => self.scan_ident(),
            _ => y::HINT_IDENT_OR_NUMBER_WITH_SCALE,
        }
    }

    fn scan_query_block_name(&mut self) -> u32 {
        self.skip(1);
        self.start_token();
        let token = match self.peek_class() {
            HintChar::Ident | HintChar::Digit | HintChar::Mb => self.scan_ident(),
            quote @ (HintChar::Backquote | HintChar::Doublequote) => self.scan_quoted(quote),
            _ => y::HINT_ERROR,
        };
        if token == y::HINT_ARG_IDENT {
            y::HINT_ARG_QB_NAME
        } else {
            y::HINT_ERROR
        }
    }

    fn scan_ident_or_keyword(&mut self) -> u32 {
        loop {
            match self.peek_class() {
                HintChar::Ident | HintChar::Digit => self.skip(1),
                HintChar::Mb => return self.scan_ident(),
                _ => return hint_keyword(self.token()).map_or(y::HINT_ARG_IDENT, |symbol| symbol.tok),
            }
        }
    }

    fn scan_number_or_multiplier_or_ident(&mut self) -> u32 {
        self.skip(1);
        loop {
            match self.peek_class() {
                HintChar::Digit => self.skip(1),
                HintChar::Dot => return self.scan_fraction_digits(),
                HintChar::Ident => return self.scan_multiplier_or_ident(),
                HintChar::Mb => return self.scan_ident(),
                _ => return y::HINT_ARG_NUMBER,
            }
        }
    }

    fn scan_fraction_digits(&mut self) -> u32 {
        self.skip(1);
        if self.peek_class() != HintChar::Digit {
            return y::HINT_ERROR;
        }
        loop {
            match self.peek_class() {
                HintChar::Digit => self.skip(1),
                HintChar::Ident | HintChar::Mb => return y::HINT_ERROR,
                _ => return y::HINT_ARG_FLOATING_POINT_NUMBER,
            }
        }
    }

    fn class_at(&self, i: usize) -> HintChar {
        self.text.get(i).map_or(HintChar::Eof, |&c| self.map[c as usize])
    }

    fn peek_class(&self) -> HintChar {
        self.class_at(self.ptr)
    }

    fn peek_class2(&self) -> HintChar {
        self.class_at(self.ptr + 1)
    }

    fn skip(&mut self, n: usize) {
        self.ptr += n;
        self.yyleng += n;
    }

    fn skip_newline(&mut self) {
        self.skip(1);
        self.lineno += 1;
    }

    /// False: the bytes are no character.
    fn skip_mb(&mut self) -> bool {
        let n = self.lip.cs.ismbchar(&self.text[self.ptr..]);
        self.skip(n.max(1));
        n > 0
    }

    fn adjust_token(&mut self) {
        self.yytext = self.ptr;
        self.yyleng = 0;
    }

    fn start_token(&mut self) {
        self.adjust_token();
        self.raw_yytext = self.ptr;
    }
}
