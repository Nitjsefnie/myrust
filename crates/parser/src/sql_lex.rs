// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/sql_lex.cc and `Lex_input_stream` of sql/sql_lex.h.

//! The scanner: from the statement's text to tokens.
//!
//! MySQL copies the text into a second buffer as it reads, without the comments that are for other versions ("cpp").
//! Here only the places that are left out are noted, so that a position in that second text is a position in the
//! first minus what was left out before it; `CppText` makes the text itself if somebody wants it.

use crate::client_charset::{ClientCharset, LexState, StateMaps};
use crate::error::{ErrorArg, Level, Message, Reported, Warning};
use crate::lex_string::LexString;
use crate::parse_location::{Pos, SymbolLocation};
use crate::sql_digest::SqlDigestState;
use crate::sql_lex_hash::{Group, sql_keyword, sql_keyword_or_func};
use crate::sql_yacc::{self as y, Value};
use crate::{ParserOptions, sql_mode};
use errors::*;
use strings::{CharsetInfo, MY_CHAR_CTR, MY_CHAR_L, MY_CHAR_NMR, MY_CHAR_SPC, MY_CHAR_U, MY_CHAR_X};

/// The version that `/*!NNNNN ... */` is compared with.
const MYSQL_VERSION_ID: u32 = 90704;

/// `enum_comment_state`
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum InComment {
    No,
    Preserve,
    Discard,
}

/// Something of the raw text that the text without comments has not, or has a space for.
#[derive(Clone, Copy, Debug)]
struct Gap {
    raw_start: u32,
    raw_end: u32,
    space: bool,
}

/// The text without version comments, from the raw one.
#[derive(Clone, Debug, Default)]
pub struct CppText {
    gaps: Vec<Gap>,
}

impl CppText {
    /// Whether it is the raw text.
    pub fn is_raw(&self) -> bool {
        self.gaps.is_empty()
    }

    /// The whole text without comments.
    pub fn text(&self, raw: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(raw.len());
        self.append(raw, 0, u32::MAX, &mut out);
        out
    }

    /// Appends the part from `from` to `to`, offsets in the text without comments.
    pub fn append(&self, raw: &[u8], from: u32, to: u32, out: &mut Vec<u8>) {
        // Where the piece begins, in both texts.
        let (mut cpp_at, mut raw_at) = (0, 0);
        let mut piece = |cpp_start: u32, bytes: &[u8]| {
            let end = cpp_start + bytes.len() as u32;
            let (a, b) = (from.max(cpp_start), to.min(end));
            if a < b {
                out.extend_from_slice(&bytes[(a - cpp_start) as usize..(b - cpp_start) as usize]);
            }
        };
        for gap in &self.gaps {
            piece(cpp_at, &raw[raw_at as usize..gap.raw_start as usize]);
            cpp_at += gap.raw_start - raw_at;
            if gap.space {
                piece(cpp_at, b" ");
                cpp_at += 1;
            }
            raw_at = gap.raw_end;
        }
        piece(cpp_at, raw.get(raw_at as usize..).unwrap_or(b""));
    }
}

/// `m_body_utf8`: the body of a stored program or view in UTF-8, literals converted and introducers left out.
struct BodyUtf8 {
    text: Vec<u8>,
    /// `m_cpp_utf8_processed_ptr`
    processed: u32,
}

/// `Lex_input_stream`
pub struct LexInputStream<'a> {
    text: &'a [u8],
    pub cs: &'a dyn ClientCharset,
    maps: &'static StateMaps,
    ctype: &'static [u8; 256],
    use_mb: bool,
    sql_mode: u64,
    default_collation_for_utf8mb4: &'static CharsetInfo,

    /// `m_ptr`: offset of the next byte. May be one past the end after the end of the text was read.
    ptr: u32,
    /// How many bytes less the text without comments has up to `ptr`.
    skipped: u32,
    tok_start: u32,
    cpp_tok_start: u32,
    echo: bool,
    gap_start: u32,
    cpp: CppText,
    /// Bytes that MySQL changes in the statement's text while it reads: offset and new value.
    patches: Vec<(u32, u8)>,

    pub yylineno: u32,
    next_state: LexState,
    lookahead: Option<(u32, Value)>,
    /// `yylloc`: the place of the token read last.
    pub yylloc: Pos,
    in_comment: InComment,
    /// `m_echo_saved`, `in_comment_saved`
    saved: (bool, InComment),
    cpp_text_start: u32,
    cpp_text_end: u32,
    underscore_cs: Option<&'static CharsetInfo>,
    body_utf8: Option<BodyUtf8>,

    pub found_semicolon: Option<u32>,
    pub ignore_space: bool,
    pub stmt_prepare_mode: bool,
    pub multi_statements: bool,
    /// A part of a statement is parsed: warnings about its character sets were given when the whole was.
    pub is_partial_parser: bool,
    /// The text has a comment: an empty statement is no error then.
    pub has_comment: bool,
    pub warnings: Vec<Warning>,
    /// `m_digest`: the digest of the statement, if somebody wants it.
    pub digest: Option<Box<SqlDigestState>>,
    /// The token was put into the digest before its hints were read.
    skip_digest: bool,
}

/// What `get_charset_by_csname(name, MY_CS_PRIMARY)` finds: `utf8` is `utf8mb3`.
pub fn get_charset_by_csname(name: &[u8]) -> Option<&'static CharsetInfo> {
    if name.eq_ignore_ascii_case(b"utf8") {
        return Some(strings::my_charset_utf8mb3_general_ci);
    }
    strings::find_primary(name)
}

fn is_deprecated(csname: &str) -> bool {
    matches!(csname, "ucs2" | "macroman" | "macce" | "dec8" | "hp8")
}

#[allow(dead_code)] // The rest of its methods are for the actions of the grammar.
impl<'a> LexInputStream<'a> {
    pub fn new(text: &'a [u8], options: &ParserOptions<'a>) -> LexInputStream<'a> {
        let cs = options.charset;
        LexInputStream {
            text,
            cs,
            maps: cs.state_maps(),
            ctype: cs.ctype(),
            use_mb: cs.use_mb(),
            sql_mode: options.sql_mode,
            default_collation_for_utf8mb4: options.default_collation_for_utf8mb4,
            ptr: 0,
            skipped: 0,
            tok_start: 0,
            cpp_tok_start: 0,
            echo: true,
            gap_start: 0,
            cpp: CppText::default(),
            patches: Vec::new(),
            yylineno: 1,
            next_state: LexState::Start,
            lookahead: options.selector.token().map(|t| (t, Value::None)),
            yylloc: Pos::default(),
            in_comment: InComment::No,
            saved: (true, InComment::No),
            cpp_text_start: 0,
            cpp_text_end: 0,
            underscore_cs: None,
            body_utf8: None,
            found_semicolon: None,
            ignore_space: options.sql_mode & sql_mode::MODE_IGNORE_SPACE != 0,
            stmt_prepare_mode: options.prepare,
            multi_statements: options.multi_statements,
            is_partial_parser: options.selector.token().is_some(),
            has_comment: false,
            warnings: Vec::new(),
            digest: options.digest.map(|length| Box::new(SqlDigestState::new(length))),
            skip_digest: false,
        }
    }

    /// The raw text, without what `patches` changes.
    pub fn text(&self) -> &'a [u8] {
        self.text
    }

    pub fn sql_mode(&self) -> u64 {
        self.sql_mode
    }

    /// The parser has a whole statement and `;` follows: if several are allowed, scanning ends here and the next one
    /// begins at `found_semicolon`.
    pub fn end_of_statement(&mut self) {
        if self.multi_statements && !self.eof() {
            self.next_state = LexState::End;
            self.found_semicolon = Some(self.ptr);
        }
    }

    pub fn raw(&self, at: SymbolLocation) -> &'a [u8] {
        let end = (at.end as usize).min(self.text.len());
        &self.text[(at.start as usize).min(end)..end]
    }

    /// The text without comments between two of its offsets.
    pub fn cpp_text(&self, from: u32, to: u32) -> Vec<u8> {
        let mut out = Vec::with_capacity(to.saturating_sub(from) as usize);
        self.cpp.append(self.text, from, to, &mut out);
        out
    }

    pub fn take_cpp(&mut self) -> (CppText, Vec<(u32, u8)>) {
        (std::mem::take(&mut self.cpp), std::mem::take(&mut self.patches))
    }

    // Reading bytes.

    #[inline]
    fn at(&self, i: u32) -> u8 {
        self.text.get(i as usize).copied().unwrap_or(0)
    }

    #[inline]
    fn yy_get(&mut self) -> u8 {
        let c = self.at(self.ptr);
        self.yy_skipn(1);
        c
    }

    fn yy_get_last(&self) -> u8 {
        self.at(self.ptr - 1)
    }

    #[inline]
    fn yy_peek(&self) -> u8 {
        self.at(self.ptr)
    }

    fn yy_peekn(&self, n: u32) -> u8 {
        self.at(self.ptr + n)
    }

    #[inline]
    fn yy_unget(&mut self) {
        self.ptr -= 1;
        if !self.echo {
            self.skipped -= 1;
        }
    }

    fn yy_skip(&mut self) {
        self.yy_skipn(1);
    }

    #[inline]
    fn yy_skipn(&mut self, n: u32) {
        self.ptr += n;
        if !self.echo {
            self.skipped += n;
        }
    }

    /// `yyUnput`: puts another byte in place of the one read last.
    fn yy_unput(&mut self, c: u8) {
        self.yy_unget();
        self.patches.push((self.ptr, c));
    }

    fn set_echo(&mut self, echo: bool) {
        if self.echo && !echo {
            self.gap_start = self.ptr;
        } else if !self.echo && echo && self.gap_start < self.ptr {
            self.cpp.gaps.push(Gap {
                raw_start: self.gap_start,
                raw_end: self.ptr,
                space: false,
            });
        }
        self.echo = echo;
    }

    /// The byte before `cpp_ptr` in the text without comments. Called right after a gap ended.
    fn cpp_last(&self) -> u8 {
        let mut at = self.ptr;
        for gap in self.cpp.gaps.iter().rev() {
            if gap.raw_end != at {
                break;
            }
            if gap.space {
                return b' ';
            }
            at = gap.raw_start;
        }
        self.at(at - 1)
    }

    fn eof(&self) -> bool {
        self.ptr as usize >= self.text.len()
    }

    /// The rest of the text, from the byte read last.
    fn rest(&self) -> &'a [u8] {
        self.text.get(self.ptr as usize - 1..).unwrap_or(b"")
    }

    pub fn cpp_ptr(&self) -> u32 {
        self.ptr - self.skipped
    }

    pub fn ptr(&self) -> u32 {
        self.ptr
    }

    pub fn tok_start(&self) -> u32 {
        self.tok_start
    }

    pub fn cpp_tok_start(&self) -> u32 {
        self.cpp_tok_start
    }

    fn start_token(&mut self) {
        self.tok_start = self.ptr;
        self.cpp_tok_start = self.cpp_ptr();
    }

    /// The length of the token, without the byte read last.
    fn yy_length(&self) -> u32 {
        self.ptr - self.tok_start - 1
    }

    fn is(&self, c: u8, bits: u8) -> bool {
        self.ctype[c as usize] & bits != 0
    }
    fn isdigit(&self, c: u8) -> bool {
        self.is(c, MY_CHAR_NMR)
    }
    fn isxdigit(&self, c: u8) -> bool {
        self.is(c, MY_CHAR_X)
    }
    fn isspace(&self, c: u8) -> bool {
        self.is(c, MY_CHAR_SPC)
    }

    /// `get_lineno`
    pub fn get_lineno(&self, raw: u32) -> u32 {
        let mut line = 1;
        let mut i = 0;
        let end = (raw as usize).min(self.text.len());
        while i < end {
            let c = self.text[i];
            if self.use_mb && c >= 0x80 {
                let n = self.cs.ismbchar(&self.text[i..]);
                if n > 0 {
                    i += n;
                    continue;
                }
            }
            line += (c == b'\n') as u32;
            i += 1;
        }
        line
    }

    // Warnings.

    pub fn push_warning(&mut self, message: Message) {
        self.warnings.push(Warning {
            level: Level::Warning,
            message,
        });
    }

    pub fn push_note(&mut self, message: Message) {
        self.warnings.push(Warning {
            level: Level::Note,
            message,
        });
    }

    /// `push_deprecated_warn`
    pub fn push_deprecated_warn(&mut self, old: &str, new: &str) {
        self.push_warning(Message::new(ER_WARN_DEPRECATED_SYNTAX, vec![old.into(), new.into()]));
    }

    /// `push_deprecated_warn_no_replacement`
    pub fn push_deprecated_warn_no_replacement(&mut self, old: &str) {
        self.push_warning(Message::new(ER_WARN_DEPRECATED_SYNTAX_NO_REPLACEMENT, vec![old.into()]));
    }

    /// `warn_on_deprecated_charset`
    pub fn warn_on_deprecated_charset(&mut self, cs: &CharsetInfo, alias: &[u8]) {
        if self.is_partial_parser {
            return;
        }
        if *cs == *strings::my_charset_utf8mb3_general_ci {
            if alias.eq_ignore_ascii_case(b"utf8") {
                self.push_warning(Message::new(ER_DEPRECATED_UTF8_ALIAS, vec![]));
            } else {
                self.push_deprecated_warn("utf8mb3", "utf8mb4");
            }
        } else if is_deprecated(cs.csname) {
            self.push_deprecated_warn(cs.csname, "utf8mb4");
        }
    }

    /// `warn_on_deprecated_collation`
    pub fn warn_on_deprecated_collation(&mut self, collation: &CharsetInfo) {
        if self.is_partial_parser {
            return;
        }
        let name: ErrorArg = collation.m_coll_name.into();
        if collation.csname == "utf8mb3" {
            self.push_warning(Message::new(ER_WARN_DEPRECATED_UTF8MB3_COLLATION, vec![name]));
        } else if is_deprecated(collation.csname) {
            self.push_warning(Message::new(
                ER_WARN_DEPRECATED_COLLATION,
                vec![name, collation.csname.into(), "utf8mb4".into()],
            ));
        }
    }

    fn warn_nested_comment(&mut self) {
        self.push_warning(Message {
            code: ER_WARN_DEPRECATED_SYNTAX_NO_REPLACEMENT,
            text: ER_WARN_DEPRECATED_NESTED_COMMENT_SYNTAX,
            format: None,
            args: vec![],
        });
    }

    // The error of a statement that does not parse.

    /// `THD::vsyntax_error_at` at an offset of the raw text; `text` is the first argument of `ER_PARSE_ERROR`.
    pub fn parse_error_at(&self, raw: u32, text: ErrorArg) -> Reported {
        let mut near = self.near(raw as usize, self.text.len());
        // An error message has room for 80 characters of it.
        near.truncate(511);
        Box::new(Message::new(
            ER_PARSE_ERROR,
            vec![
                text,
                ErrorArg::Str(near.into()),
                ErrorArg::Int(self.get_lineno(raw) as i64),
            ],
        ))
    }

    /// The text between two offsets as `ErrConvString` shows it.
    pub fn near(&self, raw: usize, end: usize) -> Vec<u8> {
        let rest = self.text.get(raw..end).unwrap_or(b"");
        let mut rest = rest[..rest.len().min(600)].to_vec();
        for &(at, c) in &self.patches {
            if let Some(byte) = (at as usize).checked_sub(raw).and_then(|i| rest.get_mut(i)) {
                *byte = c;
            }
        }
        if let Some(end) = rest.iter().position(|&c| c == 0) {
            rest.truncate(end);
        }
        let mut out = Vec::new();
        if self.cs.info().csname == "binary" {
            for c in rest {
                match c {
                    0x20..=0x7e => out.push(c),
                    _ => out.extend(format!("\\x{c:02X}").bytes()),
                }
            }
        } else {
            self.cs.to_utf8mb3(&rest, &mut out);
        }
        out
    }

    // The UTF-8 body.

    /// `body_utf8_start`: from here on, an offset in the text without comments, the body is wanted in UTF-8.
    pub fn body_utf8_start(&mut self, begin: u32) {
        self.body_utf8 = Some(BodyUtf8 {
            text: Vec::new(),
            processed: begin,
        });
    }

    /// `body_utf8_append(ptr, end_ptr)`: what lies before `ptr` belongs to the body, what follows to `end` does not.
    pub fn body_utf8_append(&mut self, ptr: u32, end: u32) {
        let Some(body) = &mut self.body_utf8 else { return };
        if body.processed >= ptr {
            return;
        }
        self.cpp.append(self.text, body.processed, ptr, &mut body.text);
        body.processed = end;
    }

    fn body_utf8_append_literal(&mut self, text: &[u8], cs: Option<&'static CharsetInfo>, end: u32) {
        let Some(body) = &mut self.body_utf8 else { return };
        match cs {
            // An introducer names another character set than the client's.
            Some(cs) if cs.csname != self.cs.info().csname => {
                crate::client_charset::convert_to_utf8mb3(cs, text, &mut body.text)
            }
            _ => {
                self.cs.to_utf8mb3(text, &mut body.text);
            }
        }
        body.processed = end;
    }

    /// `get_body_utf8_str`
    pub fn body_utf8(&self) -> &[u8] {
        self.body_utf8.as_ref().map_or(b"", |body| &body.text)
    }

    // The pieces of tokens.

    /// `get_token`: the text of the token from `skip` on, and gives back the byte read last.
    fn get_token(&mut self, skip: u32, length: u32) -> LexString {
        self.yy_unget();
        self.cpp_text_start = self.cpp_tok_start + skip;
        self.cpp_text_end = self.cpp_text_start + length;
        let start = (self.tok_start + skip) as usize;
        LexString::new(&self.text[start..start + length as usize])
    }

    /// `get_quoted_token`: the same with every double quote made one.
    fn get_quoted_token(&mut self, skip: u32, length: u32, quote: u8) -> LexString {
        self.yy_unget();
        self.cpp_text_start = self.cpp_tok_start + skip;
        self.cpp_text_end = self.cpp_text_start + length;
        let mut from = (self.tok_start + skip) as usize;
        let mut to = Vec::with_capacity(length as usize);
        while to.len() < length as usize {
            let c = self.text[from];
            to.push(c);
            from += 1;
            if c == quote {
                from += 1;
                self.cpp_text_start += 1;
            }
        }
        to.into()
    }

    /// `get_text`: a string without its quotes and escapes. `None`: it has no end.
    fn get_text(&mut self, pre_skip: u32, post_skip: u32) -> Option<LexString> {
        let sep = self.yy_get_last();
        let escapes = self.sql_mode & sql_mode::MODE_NO_BACKSLASH_ESCAPES == 0;
        let mut found_escape = false;
        while !self.eof() {
            let c = self.yy_get();
            if self.use_mb && c >= 0x80 {
                let n = self.cs.ismbchar(self.rest());
                if n > 0 {
                    self.yy_skipn(n as u32 - 1);
                    continue;
                }
            }
            if c == b'\\' && escapes {
                found_escape = true;
                if self.eof() {
                    return None;
                }
                self.yy_skip();
            } else if c == sep {
                if self.yy_get() == sep {
                    found_escape = true;
                    continue;
                }
                self.yy_unget();
                self.cpp_text_start = self.cpp_tok_start + pre_skip;
                self.cpp_text_end = self.cpp_ptr() - post_skip;
                let text = &self.text[(self.tok_start + pre_skip) as usize..(self.ptr - post_skip) as usize];
                return Some(if found_escape {
                    self.unescape(text, sep, escapes).into()
                } else {
                    LexString::new(text)
                });
            }
        }
        None
    }

    fn unescape(&self, text: &[u8], sep: u8, escapes: bool) -> Vec<u8> {
        let mut to = Vec::with_capacity(text.len());
        let mut i = 0;
        while i < text.len() {
            let c = text[i];
            if self.use_mb && c >= 0x80 {
                let n = self.cs.ismbchar(&text[i..]);
                if n > 0 {
                    to.extend_from_slice(&text[i..i + n]);
                    i += n;
                    continue;
                }
            }
            if escapes && c == b'\\' && i + 1 < text.len() {
                i += 1;
                match text[i] {
                    b'n' => to.push(b'\n'),
                    b't' => to.push(b'\t'),
                    b'r' => to.push(b'\r'),
                    b'b' => to.push(8),
                    b'0' => to.push(0),
                    b'Z' => to.push(0o32),
                    // For LIKE to see it.
                    c @ (b'_' | b'%') => to.extend([b'\\', c]),
                    c => to.push(c),
                }
            } else {
                to.push(c);
                // Of two quotes one.
                i += (c == sep) as usize;
            }
            i += 1;
        }
        to
    }

    /// `get_dollar_quoted_text`: the range of the text between `$tag$` and `$tag$`, in the raw text.
    fn get_dollar_quoted_text(&mut self, tag_len: u32) -> Option<std::ops::Range<u32>> {
        let left_delim = self.tok_start;
        self.yy_skipn(tag_len + 1);
        let body_start = self.ptr;
        // How much of the right delimiter was seen; 0 in the text itself.
        let mut delim_pos = 0;
        let mut in_delimiter = false;
        while !self.eof() {
            let c = self.yy_get();
            if in_delimiter {
                delim_pos += 1;
                if c == self.at(left_delim + delim_pos) {
                    if delim_pos == tag_len + 1 {
                        return Some(body_start..self.ptr - tag_len - 2);
                    }
                } else {
                    in_delimiter = false;
                    delim_pos = 0;
                }
            } else {
                if self.use_mb && c >= 0x80 {
                    let n = self.cs.ismbchar(self.rest());
                    if n > 1 {
                        self.yy_skipn(n as u32 - 1);
                        continue;
                    }
                }
                in_delimiter = c == b'$';
            }
        }
        None
    }

    /// `find_keyword`
    fn find_keyword(&mut self, len: u32, function: bool) -> Option<(u32, Value)> {
        let name = &self.text[self.tok_start as usize..(self.tok_start + len) as usize];
        let symbol = if function {
            sql_keyword_or_func(name)
        } else {
            sql_keyword(name)
        }?;
        if symbol.tok == y::NOT_SYM && self.sql_mode & sql_mode::MODE_HIGH_NOT_PRECEDENCE != 0 {
            return Some((y::NOT2_SYM, Value::None));
        }
        if symbol.tok == y::OR_OR_SYM && self.sql_mode & sql_mode::MODE_PIPES_AS_CONCAT == 0 {
            self.push_deprecated_warn("|| as a synonym for OR", "OR");
            return Some((y::OR2_SYM, Value::None));
        }
        if symbol.group == Group::HintableKeywords {
            self.skip_digest = true;
            if let Some(digest) = &mut self.digest {
                digest.add_token(symbol.tok, b"");
            }
            return Some(match self.consume_optimizer_hints() {
                Ok(hints) => (symbol.tok, Value::VOptionBoxPtHintList(hints)),
                Err(()) => (y::ABORT_SYM, Value::None),
            });
        }
        Some((symbol.tok, Value::None))
    }

    /// `consume_optimizer_hints`
    fn consume_optimizer_hints(&mut self) -> Result<Option<Box<crate::PtHintList>>, ()> {
        let mut whitespace = 0;
        let mut newlines = 0;
        while self.maps.main_map[self.yy_peekn(whitespace) as usize] == LexState::Skip {
            newlines += (self.yy_peekn(whitespace) == b'\n') as u32;
            whitespace += 1;
        }
        let at = (self.ptr + whitespace) as usize;
        if self.text.get(at..at + 3) != Some(b"/*+") {
            return Ok(None);
        }
        self.yylineno += newlines;
        self.yy_skipn(whitespace);
        let parsed = crate::sql_lex_hints::parse_hints(self, at);
        let Some(parsed) = parsed else {
            // The error is shown from "/*+" on.
            self.start_token();
            return Err(());
        };
        self.yylineno = parsed.lineno;
        self.yy_skipn(parsed.end - self.ptr);
        Ok(parsed.hints)
    }

    /// `consume_comment`: reads to the end of a comment; false if it has none.
    fn consume_comment(&mut self, nested_allowed: bool) -> bool {
        while !self.eof() {
            let c = self.yy_get();
            if nested_allowed && c == b'/' && self.yy_peek() == b'*' {
                self.warn_nested_comment();
                self.yy_unput(b'(');
                self.yy_skip();
                self.yy_skip();
                if !self.consume_comment(false) {
                    return false;
                }
                self.yy_unput(b')');
                self.yy_skip();
                continue;
            }
            if c == b'*' && self.yy_peek() == b'/' {
                self.yy_skip();
                return true;
            }
            self.yylineno += (c == b'\n') as u32;
        }
        false
    }

    /// `my_sql_parser_lex`: the next token with its value and place.
    pub fn lex(&mut self) -> (u32, Value, Pos) {
        let token = self.next_token();
        self.yylloc = token.2;
        if let Some(digest) = &mut self.digest
            && !self.skip_digest
        {
            let name: &[u8] = match &token.1 {
                Value::VLexString(name) => name,
                _ => b"",
            };
            digest.add_token(token.0, name);
        }
        self.skip_digest = false;
        token
    }

    fn next_token(&mut self) -> (u32, Value, Pos) {
        if let Some((token, value)) = self.lookahead.take() {
            return (token, value, self.token_place(self.tok_start, self.cpp_tok_start));
        }
        let (token, value) = self.lex_one_token();
        let (raw_start, cpp_start) = (self.tok_start, self.cpp_tok_start);
        if token == y::WITH {
            // WITH ROLLUP is one token: so the grammar is LALR(1).
            let next = self.lex_one_token();
            if next.0 == y::ROLLUP_SYM {
                return (y::WITH_ROLLUP_SYM, Value::None, self.token_place(raw_start, cpp_start));
            }
            self.lookahead = Some(next);
        }
        (token, value, self.token_place(raw_start, cpp_start))
    }

    fn token_place(&self, raw_start: u32, cpp_start: u32) -> Pos {
        Pos {
            cpp: SymbolLocation {
                start: cpp_start,
                end: self.cpp_ptr(),
            },
            raw: SymbolLocation {
                start: raw_start,
                end: self.ptr,
            },
        }
    }

    /// Accepts what follows in an identifier whose first byte was read, and returns the byte after it, read too.
    #[inline]
    fn ident_rest(&mut self) -> u8 {
        loop {
            let c = self.yy_get();
            if !self.maps.ident_map[c as usize] {
                return c;
            }
            if self.use_mb && c >= 0x80 {
                self.skip_mb(c);
            }
        }
    }

    /// Reads the rest of the character that begins with `c`. False: it is none.
    fn skip_mb(&mut self, c: u8) -> bool {
        match self.cs.mbcharlen(c) {
            1 => return true,
            0 if self.cs.mbmaxlenlen() < 2 => return true,
            _ => {}
        }
        let n = self.cs.ismbchar(self.rest());
        if n > 0 {
            self.yy_skipn(n as u32 - 1);
        }
        n > 0
    }

    /// `IDENT`, or `IDENT_QUOTED` for a name that may have to be converted.
    fn ident_token(&mut self, name: LexString) -> (u32, Value) {
        let token = if self.use_mb || !name.is_ascii() {
            y::IDENT_QUOTED
        } else {
            y::IDENT
        };
        self.append_token_to_body(&name, None);
        (token, Value::VLexString(name))
    }

    fn append_token_to_body(&mut self, text: &[u8], cs: Option<&'static CharsetInfo>) {
        if self.body_utf8.is_some() {
            self.body_utf8_append(self.cpp_text_start, self.cpp_text_start);
            self.body_utf8_append_literal(text, cs, self.cpp_text_end);
        }
    }

    /// `lex_one_token`
    fn lex_one_token(&mut self) -> (u32, Value) {
        const NONE: Value = Value::None;
        let state_map = &self.maps.main_map;
        let ident_map = &self.maps.ident_map;
        let mut c = 0u8;
        self.start_token();
        let mut state = self.next_state;
        self.next_state = LexState::Start;
        loop {
            match state {
                LexState::Start => {
                    loop {
                        c = self.yy_peek();
                        if state_map[c as usize] != LexState::Skip {
                            break;
                        }
                        self.yylineno += (c == b'\n') as u32;
                        self.yy_skip();
                    }
                    self.start_token();
                    c = self.yy_get();
                    state = state_map[c as usize];
                }
                LexState::Char | LexState::Skip => {
                    if c == b'-' && self.yy_peek() == b'-' && self.is(self.yy_peekn(1), MY_CHAR_SPC | MY_CHAR_CTR) {
                        state = LexState::Comment;
                        continue;
                    }
                    if c == b'-' && self.yy_peek() == b'>' {
                        self.yy_skip();
                        if self.yy_peek() == b'>' {
                            self.yy_skip();
                            return (y::JSON_UNQUOTED_SEPARATOR_SYM, NONE);
                        }
                        return (y::JSON_SEPARATOR_SYM, NONE);
                    }
                    if c == b'?' && self.stmt_prepare_mode && !ident_map[self.yy_peek() as usize] {
                        return (y::PARAM_MARKER, NONE);
                    }
                    return (c as u32, NONE);
                }
                LexState::IdentOrNchar => {
                    if self.yy_peek() != b'\'' {
                        state = LexState::Ident;
                        continue;
                    }
                    self.yy_skip();
                    match self.get_text(2, 1) {
                        Some(text) => return (y::NCHAR_STRING, Value::VLexString(text)),
                        None => state = LexState::Char,
                    }
                }
                LexState::IdentOrHex | LexState::IdentOrBin => {
                    state = match state {
                        _ if self.yy_peek() != b'\'' => LexState::Ident,
                        LexState::IdentOrHex => LexState::HexNumber,
                        _ => LexState::BinNumber,
                    }
                }
                LexState::Ident => {
                    if self.use_mb {
                        let last = self.yy_get_last();
                        if last >= 0x80 && !self.skip_mb(last) {
                            state = LexState::Char;
                            continue;
                        }
                    }
                    c = self.ident_rest();
                    let length = self.yy_length();
                    let start = self.ptr;
                    if self.ignore_space {
                        while state_map[c as usize] == LexState::Skip {
                            self.yylineno += (c == b'\n') as u32;
                            c = self.yy_get();
                        }
                    }
                    if start == self.ptr && c == b'.' && ident_map[self.yy_peek() as usize] {
                        self.next_state = LexState::IdentSep;
                    } else {
                        // A parenthesis must follow directly if it is a function.
                        self.yy_unget();
                        if let Some(found) = self.find_keyword(length, c == b'(') {
                            self.next_state = LexState::Start;
                            return found;
                        }
                        self.yy_skip();
                    }
                    let name = self.get_token(0, length);
                    if name[0] == b'_'
                        && let Some(mut cs) = get_charset_by_csname(&name[1..])
                    {
                        self.warn_on_deprecated_charset(cs, &name[1..]);
                        if *cs == *strings::my_charset_utf8mb4_0900_ai_ci {
                            cs = self.default_collation_for_utf8mb4;
                        }
                        self.underscore_cs = Some(cs);
                        self.body_utf8_append(self.cpp_text_start, self.cpp_tok_start + length);
                        return (y::UNDERSCORE_CHARSET, Value::VStaticCharsetInfo(cs));
                    }
                    return self.ident_token(name);
                }
                LexState::IdentSep => {
                    c = self.yy_get();
                    let next = self.yy_peek();
                    if ident_map[next as usize] {
                        self.next_state = LexState::IdentStart;
                        if next == b'$' {
                            self.push_deprecated_warn_no_replacement(DOLLAR_FIRST);
                        }
                    } else {
                        self.next_state = LexState::Start;
                    }
                    return (c as u32, NONE);
                }
                LexState::NumberIdent => {
                    if self.yy_get_last() == b'0' {
                        c = self.yy_get();
                        if c == b'x' || c == b'b' {
                            let hex = c == b'x';
                            loop {
                                c = self.yy_get();
                                if !(if hex {
                                    self.isxdigit(c)
                                } else {
                                    matches!(c, b'0' | b'1')
                                }) {
                                    break;
                                }
                            }
                            if self.yy_length() >= 3 && !ident_map[c as usize] {
                                let digits = self.get_token(2, self.yy_length() - 2);
                                let token = if hex { y::HEX_NUM } else { y::BIN_NUM };
                                return (token, Value::VLexString(digits));
                            }
                            self.yy_unget();
                            state = LexState::IdentStart;
                            continue;
                        }
                        self.yy_unget();
                    }
                    c = self.skip_digits();
                    if !ident_map[c as usize] {
                        state = LexState::IntOrReal;
                        continue;
                    }
                    if c == b'e' || c == b'E' {
                        // 1e1, or 1E+10
                        let digit = self.isdigit(self.yy_peek());
                        if !digit {
                            c = self.yy_get();
                        }
                        if (digit || c == b'+' || c == b'-') && self.isdigit(self.yy_peek()) {
                            self.yy_skip();
                            self.skip_digits();
                            let number = self.get_token(0, self.yy_length());
                            return (y::FLOAT_NUM, Value::VLexString(number));
                        }
                        self.yy_unget();
                    }
                    state = LexState::IdentStart;
                }
                LexState::IdentStart => {
                    c = self.ident_rest();
                    if c == b'.' && ident_map[self.yy_peek() as usize] {
                        self.next_state = LexState::IdentSep;
                    }
                    let name = self.get_token(0, self.yy_length());
                    return self.ident_token(name);
                }
                LexState::UserVariableDelimiter => {
                    let quote = c;
                    let mut double_quotes = 0;
                    loop {
                        c = self.yy_get();
                        if c == 0 {
                            self.yy_unget();
                            return (y::ABORT_SYM, NONE);
                        }
                        if self.cs.mbcharlen(c) == 1 {
                            if c == quote {
                                if self.yy_peek() != quote {
                                    break;
                                }
                                self.yy_skip();
                                double_quotes += 1;
                            }
                        } else if self.use_mb {
                            let n = self.cs.ismbchar(self.rest());
                            if n > 0 {
                                self.yy_skipn(n as u32 - 1);
                            }
                        }
                    }
                    let name = if double_quotes > 0 {
                        self.get_quoted_token(1, self.yy_length() - double_quotes - 1, quote)
                    } else {
                        self.get_token(1, self.yy_length() - 1)
                    };
                    self.yy_skip();
                    self.append_token_to_body(&name, None);
                    return (y::IDENT_QUOTED, Value::VLexString(name));
                }
                LexState::IntOrReal => {
                    if c != b'.' {
                        let number = self.get_token(0, self.yy_length());
                        return (int_token(&number), Value::VLexString(number));
                    }
                    state = LexState::Real;
                }
                LexState::Real => {
                    c = self.skip_digits();
                    if c == b'e' || c == b'E' {
                        c = self.yy_get();
                        if c == b'-' || c == b'+' {
                            c = self.yy_get();
                        }
                        if !self.isdigit(c) {
                            state = LexState::Char;
                            continue;
                        }
                        self.skip_digits();
                        let number = self.get_token(0, self.yy_length());
                        return (y::FLOAT_NUM, Value::VLexString(number));
                    }
                    let number = self.get_token(0, self.yy_length());
                    return (y::DECIMAL_NUM, Value::VLexString(number));
                }
                LexState::HexNumber | LexState::BinNumber => {
                    let hex = state == LexState::HexNumber;
                    self.yy_skip();
                    loop {
                        c = self.yy_get();
                        if !(if hex {
                            self.isxdigit(c)
                        } else {
                            matches!(c, b'0' | b'1')
                        }) {
                            break;
                        }
                    }
                    if c != b'\'' {
                        return (y::ABORT_SYM, NONE);
                    }
                    self.yy_skip();
                    // The length of the digits + 3.
                    let length = self.yy_length();
                    if hex && length % 2 == 0 {
                        return (y::ABORT_SYM, NONE);
                    }
                    let digits = self.get_token(2, length - 3);
                    let token = if hex { y::HEX_NUM } else { y::BIN_NUM };
                    return (token, Value::VLexString(digits));
                }
                LexState::CmpOp | LexState::LongCmpOp => {
                    let is_op = |c: u8| matches!(state_map[c as usize], LexState::CmpOp | LexState::LongCmpOp);
                    if is_op(self.yy_peek()) {
                        self.yy_skip();
                        if state == LexState::LongCmpOp && state_map[self.yy_peek() as usize] == LexState::CmpOp {
                            self.yy_skip();
                        }
                    }
                    if let Some(found) = self.find_keyword(self.yy_length() + 1, false) {
                        return found;
                    }
                    state = LexState::Char;
                }
                LexState::Bool => {
                    if c != self.yy_peek() {
                        state = LexState::Char;
                        continue;
                    }
                    self.yy_skip();
                    return self.find_keyword(2, false).unwrap();
                }
                LexState::StringOrDelimiter => {
                    state = if self.sql_mode & sql_mode::MODE_ANSI_QUOTES != 0 {
                        LexState::UserVariableDelimiter
                    } else {
                        LexState::String
                    };
                }
                LexState::String => {
                    let Some(text) = self.get_text(1, 1) else {
                        state = LexState::Char;
                        continue;
                    };
                    let cs = self.underscore_cs.take();
                    self.append_token_to_body(&text, cs);
                    return (y::TEXT_STRING, Value::VLexString(text));
                }
                LexState::Comment => {
                    self.has_comment = true;
                    loop {
                        c = self.yy_get();
                        if c == b'\n' || c == 0 {
                            break;
                        }
                    }
                    self.yy_unget();
                    state = LexState::Start;
                }
                LexState::LongComment => {
                    if self.yy_peek() != b'*' {
                        state = LexState::Char;
                        continue;
                    }
                    self.has_comment = true;
                    self.yy_unget();
                    self.saved = (self.echo, self.in_comment);
                    let closed = if self.yy_peekn(2) == b'!' {
                        self.in_comment = InComment::Discard;
                        self.set_echo(false);
                        self.yy_skipn(3);
                        let digits = (0..5).take_while(|&i| self.isdigit(self.yy_peekn(i))).count() as u32;
                        let mut version_len = 5;
                        if digits == 5 {
                            if self.isdigit(self.yy_peekn(5)) && self.isspace(self.yy_peekn(6)) {
                                version_len = 6;
                            } else if !self.isspace(self.yy_peekn(5)) {
                                self.push_warning(Message::new(ER_WARN_NO_SPACE_VERSION_COMMENT, vec![]));
                            }
                        }
                        let version = (0..version_len).fold(0, |n, i| n * 10 + (self.yy_peekn(i) & 15) as u32);
                        if digits < 5 || version <= MYSQL_VERSION_ID {
                            // The comment's text is code.
                            if digits == 5 {
                                self.yy_skipn(version_len);
                            }
                            self.set_echo(true);
                            state = LexState::Start;
                            continue;
                        }
                        // Made a usual comment, so that no server to which the statement is sent runs it.
                        self.yy_unput(b' ');
                        let patch = self.patches.len() - 1;
                        let closed = self.consume_comment(true);
                        if !closed {
                            self.patches.remove(patch);
                        }
                        closed
                    } else {
                        if self.in_comment != InComment::No {
                            self.warn_nested_comment();
                        }
                        self.in_comment = InComment::Preserve;
                        self.yy_skipn(2);
                        self.consume_comment(false)
                    };
                    if !closed {
                        return (y::ABORT_SYM, NONE);
                    }
                    state = LexState::Start;
                    self.set_echo(self.saved.0);
                    self.in_comment = self.saved.1;
                }
                LexState::EndLongComment => {
                    if self.in_comment == InComment::No || self.yy_peek() != b'/' {
                        state = LexState::Char;
                        continue;
                    }
                    self.yy_unget();
                    self.set_echo(self.in_comment == InComment::Preserve);
                    self.yy_skipn(2);
                    self.set_echo(true);
                    // A comment is a space, unless there is one already.
                    if !self.isspace(self.yy_peek()) && self.cpp_ptr() != 0 && !self.isspace(self.cpp_last()) {
                        let at = self.ptr;
                        match self.cpp.gaps.last_mut() {
                            Some(gap) if gap.raw_end == at => gap.space = true,
                            _ => self.cpp.gaps.push(Gap {
                                raw_start: at,
                                raw_end: at,
                                space: true,
                            }),
                        }
                        self.skipped = self.skipped.wrapping_sub(1);
                    }
                    self.in_comment = InComment::No;
                    state = LexState::Start;
                }
                LexState::SetVar => {
                    if self.yy_peek() != b'=' {
                        state = LexState::Char;
                        continue;
                    }
                    self.yy_skip();
                    return (y::SET_VAR, NONE);
                }
                LexState::Semicolon => state = LexState::Char,
                LexState::Eol => {
                    if !self.eof() {
                        state = LexState::Char;
                        continue;
                    }
                    // The end is a byte of the raw text only.
                    self.skipped = self.skipped.wrapping_add(1);
                    if self.in_comment != InComment::No {
                        return (y::ABORT_SYM, NONE);
                    }
                    self.next_state = LexState::End;
                    return (y::END_OF_INPUT, NONE);
                }
                LexState::End => {
                    if self.in_comment == InComment::Discard {
                        return (y::ABORT_SYM, NONE);
                    }
                    self.next_state = LexState::End;
                    return (0, NONE);
                }
                LexState::RealOrPoint => {
                    if self.isdigit(self.yy_peek()) {
                        state = LexState::Real;
                    } else {
                        state = LexState::IdentSep;
                        self.yy_unget();
                    }
                }
                LexState::UserEnd => {
                    match state_map[self.yy_peek() as usize] {
                        LexState::String | LexState::UserVariableDelimiter | LexState::StringOrDelimiter => {}
                        LexState::UserEnd => self.next_state = LexState::SystemVar,
                        _ => self.next_state = LexState::Hostname,
                    }
                    return (b'@' as u32, NONE);
                }
                LexState::Hostname => {
                    loop {
                        c = self.yy_get();
                        if !(self.is(c, MY_CHAR_U | MY_CHAR_L | MY_CHAR_NMR) || matches!(c, b'.' | b'_' | b'$')) {
                            break;
                        }
                    }
                    let name = self.get_token(0, self.yy_length());
                    return (y::LEX_HOSTNAME, Value::VLexString(name));
                }
                LexState::SystemVar => {
                    self.yy_skip();
                    self.next_state = if state_map[self.yy_peek() as usize] == LexState::UserVariableDelimiter {
                        LexState::Start
                    } else {
                        LexState::IdentOrKeyword
                    };
                    return (b'@' as u32, NONE);
                }
                LexState::IdentOrKeyword => {
                    // After @@: [(global | local | session) .] name
                    loop {
                        c = self.yy_get();
                        if !ident_map[c as usize] {
                            break;
                        }
                    }
                    if c == b'.' {
                        self.next_state = LexState::IdentSep;
                    }
                    let length = self.yy_length();
                    if length == 0 {
                        return (y::ABORT_SYM, NONE);
                    }
                    if let Some(found) = self.find_keyword(length, false) {
                        self.yy_unget();
                        return found;
                    }
                    let name = self.get_token(0, length);
                    let token = if name.is_ascii() { y::IDENT } else { y::IDENT_QUOTED };
                    self.append_token_to_body(&name, None);
                    return (token, Value::VLexString(name));
                }
                LexState::IdentOrDollarQuotedText => {
                    // The length of the tag between two dollars.
                    let mut len = 0;
                    let mut next = self.yy_peek();
                    while next != b'$' && ident_map[next as usize] {
                        if self.use_mb && next >= 0x80 {
                            let n = self.cs.ismbchar(&self.text[(self.ptr + len) as usize..]);
                            len += n.saturating_sub(1) as u32;
                        }
                        len += 1;
                        next = self.yy_peekn(len);
                    }
                    if next != b'$' {
                        self.push_deprecated_warn_no_replacement(DOLLAR_FIRST);
                        state = LexState::Ident;
                        continue;
                    }
                    let Some(range) = self.get_dollar_quoted_text(len) else {
                        return (y::ABORT_SYM, NONE);
                    };
                    let text = LexString::new(&self.text[range.start as usize..range.end as usize]);
                    self.cpp_text_start = range.start - self.skipped;
                    self.cpp_text_end = range.end - self.skipped;
                    self.append_token_to_body(&text, None);
                    return (y::DOLLAR_QUOTED_STRING_SYM, Value::VLexString(text));
                }
            }
        }
    }

    /// Reads digits and returns the byte after them, read too.
    fn skip_digits(&mut self) -> u8 {
        loop {
            let c = self.yy_get();
            if !self.isdigit(c) {
                return c;
            }
        }
    }
}

const DOLLAR_FIRST: &str = "$ as the first character of an unquoted identifier";

/// `int_token`: the smallest type that holds an unsigned number.
fn int_token(digits: &[u8]) -> u32 {
    let zeros = digits.iter().take_while(|&&c| c == b'0').count();
    let digits = &digits[zeros..];
    let fits = |most: &[u8]| (digits.len(), digits) <= (most.len(), most);
    match () {
        _ if fits(b"2147483647") => y::NUM,
        _ if fits(b"9223372036854775807") => y::LONG_NUM,
        _ if fits(b"18446744073709551615") => y::ULONGLONG_NUM,
        _ => y::DECIMAL_NUM,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::PtHint;

    fn tokens(text: &str, options: &ParserOptions) -> Vec<(u32, String)> {
        let mut lip = LexInputStream::new(text.as_bytes(), options);
        std::iter::from_fn(|| match lip.lex() {
            (y::END_OF_INPUT, ..) => None,
            (token, Value::VLexString(s), _) => Some((token, String::from_utf8_lossy(&s).into_owned())),
            (token, _, at) => Some((token, String::from_utf8_lossy(lip.raw(at.raw)).into_owned())),
        })
        .collect()
    }

    #[test]
    fn values_of_tokens() {
        let options = ParserOptions {
            prepare: true,
            ..Default::default()
        };
        let text = r#"'a\n\%\q''b' "c""d" `e``f` x'1F' b'01' 0x1f 1e5 1.5 .5 2147483648 9223372036854775808
            18446744073709551616 00000000001 N'g' _latin1 $t$h$$i$t$ a.1b @@global.x u@h.i-j ? := -> ->> <=>"#;
        let expected: &[(u32, &str)] = &[
            (y::TEXT_STRING, "a\n\\%q'b"),
            (y::TEXT_STRING, "c\"d"),
            (y::IDENT_QUOTED, "e`f"),
            (y::HEX_NUM, "1F"),
            (y::BIN_NUM, "01"),
            (y::HEX_NUM, "1f"),
            (y::FLOAT_NUM, "1e5"),
            (y::DECIMAL_NUM, "1.5"),
            (y::DECIMAL_NUM, ".5"),
            (y::LONG_NUM, "2147483648"),
            (y::ULONGLONG_NUM, "9223372036854775808"),
            (y::DECIMAL_NUM, "18446744073709551616"),
            (y::NUM, "00000000001"),
            (y::NCHAR_STRING, "g"),
            (y::UNDERSCORE_CHARSET, "_latin1"),
            (y::DOLLAR_QUOTED_STRING_SYM, "h$$i"),
            (y::IDENT_QUOTED, "a"),
            (b'.' as u32, "."),
            (y::IDENT_QUOTED, "1b"),
            (b'@' as u32, "@"),
            (b'@' as u32, "@"),
            (y::GLOBAL_SYM, "global"),
            (b'.' as u32, "."),
            (y::IDENT_QUOTED, "x"),
            (y::IDENT_QUOTED, "u"),
            (b'@' as u32, "@"),
            (y::LEX_HOSTNAME, "h.i"),
            (b'-' as u32, "-"),
            (y::IDENT_QUOTED, "j"),
            (y::PARAM_MARKER, "?"),
            (y::SET_VAR, ":="),
            (y::JSON_SEPARATOR_SYM, "->"),
            (y::JSON_UNQUOTED_SEPARATOR_SYM, "->>"),
            (y::EQUAL_SYM, "<=>"),
        ];
        let expected: Vec<_> = expected.iter().map(|(t, s)| (*t, s.to_string())).collect();
        assert_eq!(tokens(text, &options), expected);
    }

    /// The body of a procedure as `information_schema.ROUTINES` and SHOW CREATE PROCEDURE of MySQL show it.
    #[test]
    fn body_in_utf8() {
        let text = r#"select 'a''b\tc', _latin1'x' , `q``r`, /*!80000 1+ */ 2/*!80000 +*/3, /*!99999 no */ "d""e", n'ü', 0x1F, @a, 'z' /* c */ from `t`"#;
        let mut lip = LexInputStream::new(text.as_bytes(), &ParserOptions::default());
        lip.body_utf8_start(0);
        while lip.lex().0 != y::END_OF_INPUT {}
        let end = lip.cpp_ptr();
        lip.body_utf8_append(end, end);
        assert_eq!(
            String::from_utf8_lossy(lip.body_utf8()),
            "select 'a'b\tc', 'x' , `qq`rr`,  1+  2 + 3,  \"d\"e\", n'ü', 0x1F, @a, 'z' /* c */ from `t`"
        );
        assert_eq!(
            String::from_utf8_lossy(&lip.cpp_text(0, end)),
            r#"select 'a''b\tc', _latin1'x' , `q``r`,  1+  2 + 3,  "d""e", n'ü', 0x1F, @a, 'z' /* c */ from `t`"#
        );
    }

    #[test]
    fn hints_come_with_the_keyword() {
        let text = "select /*+ JOIN_ORDER(@q t1, t2@`x`) NO_ICP(t1@q i, j) SET_VAR(a=16M) QB_NAME(`b``c`) */";
        let (_, value, _) = LexInputStream::new(text.as_bytes(), &ParserOptions::default()).lex();
        let Value::VOptionBoxPtHintList(Some(list)) = value else {
            panic!()
        };
        let shown = format!("{:?}", list.hints);
        assert_eq!(list.hints.len(), 4);
        for part in [
            r#"qb_name: Some("q"), switch_on: true, hint_type: JoinOrder"#,
            r#"{ table: "t2", opt_query_block: Some("x") }"#,
            r#"key_list: ["i", "j"], switch_on: false, hint_type: Icp"#,
            "sys_var_value: Some(Int(16777216))",
        ] {
            assert!(shown.contains(part), "{shown}");
        }
        assert_eq!(list.hints[3], PtHint::QbName { qb_name: "b`c".into() });
    }
}
