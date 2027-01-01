// Copyright (c) 2008, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4: sql/sql_digest.cc, sql/sql_digest.h, sql/sql_digest_stream.h, sql/gen_lex_token.cc.

//! The digest of a statement: its tokens, with `?` for values and lists of values made one, so that statements that differ only in values
//! have the same.

use crate::client_charset::ClientCharset;
use crate::sql_hints as h;
use crate::sql_lex_hash::{Group, symbols};
use crate::sql_yacc as y;
use std::sync::LazyLock;
use strings::my_charset_utf8mb3_bin;

pub const TOK_GENERIC_VALUE: u32 = 1100;
const TOK_GENERIC_VALUE_LIST: u32 = 1101;
const TOK_ROW_SINGLE_VALUE: u32 = 1102;
const TOK_ROW_SINGLE_VALUE_LIST: u32 = 1103;
const TOK_ROW_MULTIPLE_VALUE: u32 = 1104;
const TOK_ROW_MULTIPLE_VALUE_LIST: u32 = 1105;
const TOK_IDENT: u32 = 1106;
/// The left part of `table@query_block`.
pub const TOK_IDENT_AT: u32 = 1107;
pub const TOK_HINT_COMMENT_OPEN: u32 = 1108;
pub const TOK_HINT_COMMENT_CLOSE: u32 = 1109;
const TOK_IN_GENERIC_VALUE_EXPRESSION: u32 = 1110;
const TOK_BY_NUMERIC_COLUMN: u32 = 1111;
const TOK_UNUSED: u32 = 1112;

const SIZE_OF_A_TOKEN: usize = 2;
const SIZE_OF_BY_NUMERIC_COLUMN_VALUE: usize = 4;
/// `NAME_LEN`
const NAME_LEN: usize = 64 * 3;

const OPEN: u32 = b'(' as u32;
const CLOSE: u32 = b')' as u32;
const COMMA: u32 = b',' as u32;
const PLUS: u32 = b'+' as u32;
const MINUS: u32 = b'-' as u32;
const SEMICOLON: u32 = b';' as u32;

/// `lex_token_string`; a token of one character has no text here.
#[derive(Clone, Copy)]
struct LexTokenString {
    text: &'static str,
    append_space: bool,
    /// An expression may begin after it: a sign there belongs to a number.
    start_expr: bool,
}

/// `lex_token_array`
static LEX_TOKEN_ARRAY: LazyLock<Vec<LexTokenString>> = LazyLock::new(|| {
    let none = LexTokenString {
        text: "(unknown)",
        append_space: true,
        start_expr: false,
    };
    let mut array = vec![none; 1112 + 1];
    let mut set = |token: u32, text: &'static str| {
        let token = token as usize;
        if token >= array.len() {
            array.resize(token + 1, none);
        }
        array[token].text = text;
    };
    for (token, text) in [
        (y::WITH_ROLLUP_SYM, "WITH ROLLUP"),
        (y::NOT2_SYM, "!"),
        (y::OR2_SYM, "||"),
        (y::PARAM_MARKER, "?"),
        (y::SET_VAR, ":="),
        (y::UNDERSCORE_CHARSET, "(_charset)"),
        (y::END_OF_INPUT, ""),
        (y::JSON_SEPARATOR_SYM, "->"),
        (y::JSON_UNQUOTED_SEPARATOR_SYM, "->>"),
        (y::BIN_NUM, "(bin)"),
        (y::DECIMAL_NUM, "(decimal)"),
        (y::FLOAT_NUM, "(float)"),
        (y::HEX_NUM, "(hex)"),
        (y::LEX_HOSTNAME, "(hostname)"),
        (y::LONG_NUM, "(long)"),
        (y::NUM, "(num)"),
        (y::TEXT_STRING, "(text)"),
        (y::NCHAR_STRING, "(nchar)"),
        (y::ULONGLONG_NUM, "(ulonglong)"),
        (y::IDENT, "(id)"),
        (y::IDENT_QUOTED, "(id_quoted)"),
    ] {
        set(token, text);
    }
    for symbol in symbols() {
        let fits = (symbol.group == Group::Hints) == (1000..1100).contains(&symbol.tok);
        debug_assert!(fits, "{symbol:?}");
        set(symbol.tok, symbol.name);
    }
    for (token, text) in [
        (TOK_GENERIC_VALUE, "?"),
        (TOK_GENERIC_VALUE_LIST, "?, ..."),
        (TOK_ROW_SINGLE_VALUE, "(?)"),
        (TOK_ROW_SINGLE_VALUE_LIST, "(?) /* , ... */"),
        (TOK_ROW_MULTIPLE_VALUE, "(...)"),
        (TOK_ROW_MULTIPLE_VALUE_LIST, "(...) /* , ... */"),
        (TOK_IDENT, "(tok_id)"),
        (TOK_IDENT_AT, "(tok_id_at)"),
        (TOK_HINT_COMMENT_OPEN, "/*+"),
        (TOK_HINT_COMMENT_CLOSE, "*/"),
        (TOK_IN_GENERIC_VALUE_EXPRESSION, "IN (...)"),
        (TOK_BY_NUMERIC_COLUMN, "(by_num_col)"),
        (TOK_UNUSED, "UNUSED"),
    ] {
        set(token, text);
    }
    array[b'@' as usize].append_space = false;
    for c in b"(,|&+-*/%^" {
        array[*c as usize].start_expr = true;
    }
    for token in [
        y::EVERY_SYM,
        y::AT_SYM,
        y::STARTS_SYM,
        y::ENDS_SYM,
        y::DEFAULT_SYM,
        y::RETURN_SYM,
        y::IF,
        y::ELSEIF_SYM,
        y::CASE_SYM,
        y::WHEN_SYM,
        y::WHILE_SYM,
        y::UNTIL_SYM,
        y::SELECT_SYM,
        y::OR_SYM,
        y::OR2_SYM,
        y::XOR,
        y::AND_SYM,
        y::AND_AND_SYM,
        y::NOT_SYM,
        y::BETWEEN_SYM,
        y::LIKE,
        y::REGEXP,
        y::EQ,
        y::EQUAL_SYM,
        y::NE,
        y::LT,
        y::GT_SYM,
        y::LE,
        y::GE,
        y::THEN_SYM,
        y::ELSE,
        y::SHIFT_LEFT,
        y::SHIFT_RIGHT,
        y::INTERVAL_SYM,
        y::DIV_SYM,
        y::MOD_SYM,
    ] {
        array[token as usize].start_expr = true;
    }
    array
});

/// `sql_digest_storage`: the tokens, two bytes each, with the names of identifiers between them.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SqlDigestStorage {
    full: bool,
    token_array: Vec<u8>,
    /// `max_digest_length`
    token_array_length: usize,
}

impl SqlDigestStorage {
    /// What [`SqlDigestStorage::bytes`] gave, to be read.
    pub fn from_bytes(token_array: Vec<u8>) -> SqlDigestStorage {
        SqlDigestStorage {
            full: false,
            token_array_length: token_array.len(),
            token_array,
        }
    }

    #[inline]
    fn read_token(&self, index: usize) -> Option<u32> {
        let bytes = self.token_array.get(index..)?.first_chunk()?;
        Some(u16::from_le_bytes(*bytes).into())
    }

    /// Room for so many bytes; if there is none, nothing more is stored.
    fn has_room(&mut self, bytes: usize) -> bool {
        self.full |= self.token_array.len() + bytes > self.token_array_length;
        !self.full
    }

    #[inline]
    fn store_token(&mut self, token: u32) {
        // A short token may still fit where a name did not.
        if self.token_array.len() + SIZE_OF_A_TOKEN <= self.token_array_length {
            self.token_array.extend_from_slice(&(token as u16).to_le_bytes());
        } else {
            self.full = true;
        }
    }

    fn store_token_identifier(&mut self, token: u32, name: &[u8]) {
        if self.has_room(2 * SIZE_OF_A_TOKEN + name.len()) {
            self.token_array.extend_from_slice(&(token as u16).to_le_bytes());
            self.token_array.extend_from_slice(&(name.len() as u16).to_le_bytes());
            self.token_array.extend(name);
        }
    }

    fn store_by_numeric_column_token(&mut self, value: u32) {
        if self.has_room(SIZE_OF_A_TOKEN + SIZE_OF_BY_NUMERIC_COLUMN_VALUE) {
            self.token_array.extend((TOK_BY_NUMERIC_COLUMN as u16).to_le_bytes());
            self.token_array.extend(value.to_le_bytes());
        }
    }

    fn drop_tokens(&mut self, count: usize) {
        self.token_array
            .truncate(self.token_array.len() - count * SIZE_OF_A_TOKEN);
    }

    /// What `compute_digest_hash` makes the SHA-256 of.
    pub fn bytes(&self) -> &[u8] {
        &self.token_array
    }

    /// `compute_digest_text`, in `utf8mb3`. `from` is the character set of the statement.
    pub fn compute_digest_text(&self, from: &dyn ClientCharset) -> Vec<u8> {
        let mut out = Vec::new();
        let mut at = 0;
        // A space comes only once there is something after it.
        let mut add_space = false;
        while let Some(token) = self.read_token(at) {
            at += SIZE_OF_A_TOKEN;
            let Some(data) = LEX_TOKEN_ARRAY.get(token as usize).filter(|_| token > 0) else {
                return out;
            };
            match token {
                y::IDENT | y::IDENT_QUOTED | TOK_IDENT | TOK_IDENT_AT => {
                    let Some(length) = self.read_token(at) else { return out };
                    at += SIZE_OF_A_TOKEN;
                    let Some(name) = self.token_array.get(at..at + length as usize) else {
                        return out;
                    };
                    at += name.len();
                    let mut converted = Vec::new();
                    let name = if from.is_system_charset() {
                        name
                    } else {
                        if my_charset_utf8mb3_bin.mbmaxlen as usize * name.len() > NAME_LEN {
                            if std::mem::take(&mut add_space) {
                                out.push(b' ');
                            }
                            out.extend(b"...");
                            continue;
                        }
                        if from.to_utf8mb3(name, &mut converted) != 0 {
                            continue;
                        }
                        &converted[..]
                    };
                    if name.is_empty() {
                        continue;
                    }
                    if add_space {
                        out.push(b' ');
                    }
                    out.push(b'`');
                    out.extend(name);
                    out.push(b'`');
                    add_space = token != TOK_IDENT_AT;
                }
                TOK_BY_NUMERIC_COLUMN => {
                    let Some(value) = self.token_array.get(at..at + SIZE_OF_BY_NUMERIC_COLUMN_VALUE) else {
                        return out;
                    };
                    at += value.len();
                    if add_space {
                        out.push(b' ');
                    }
                    let value = u32::from_le_bytes(value.try_into().expect("so many were taken"));
                    out.extend(value.to_string().into_bytes());
                    add_space = true;
                }
                _ => {
                    if std::mem::take(&mut add_space) {
                        out.push(b' ');
                    }
                    match token {
                        ..256 => out.push(token as u8),
                        _ => out.extend(data.text.as_bytes()),
                    }
                    add_space = data.append_space;
                }
            }
        }
        out
    }
}

/// `sql_digest_state`: a digest that is being made.
#[derive(Clone, Debug)]
pub struct SqlDigestState {
    /// Behind the last name: what lies before it is not looked at again.
    last_peekable_index: usize,
    pub digest_storage: SqlDigestStorage,
}

impl SqlDigestState {
    pub fn new(max_digest_length: usize) -> SqlDigestState {
        SqlDigestState {
            last_peekable_index: 0,
            digest_storage: SqlDigestStorage {
                token_array_length: max_digest_length,
                // Most statements fit, and it does not grow step by step.
                token_array: Vec::with_capacity(max_digest_length.min(256)),
                ..SqlDigestStorage::default()
            },
        }
    }

    /// `peek_last_two_tokens`, `peek_last_three_tokens`: the last token first.
    fn peek_last_tokens<const N: usize>(&self) -> [u32; N] {
        let mut tokens = [TOK_UNUSED; N];
        let mut rest = &self.digest_storage.token_array[self.last_peekable_index..];
        for token in &mut tokens {
            let Some((before, last)) = rest.split_last_chunk() else {
                break;
            };
            *token = u16::from_le_bytes(*last).into();
            rest = before;
        }
        tokens
    }

    /// `digest_add_token`; `name` is the text of an identifier.
    pub fn add_token(&mut self, mut token: u32, name: &[u8]) {
        if self.digest_storage.full {
            return;
        }
        match token {
            y::END_OF_INPUT => {}
            y::NUM | y::LONG_NUM | y::ULONGLONG_NUM | y::DECIMAL_NUM | y::FLOAT_NUM | y::BIN_NUM | y::HEX_NUM => {
                // A sign before it is a part of the value, unless it stands between two operands.
                loop {
                    let [last, before] = self.peek_last_tokens();
                    let start_expr = LEX_TOKEN_ARRAY.get(before as usize).is_some_and(|t| t.start_expr);
                    if !matches!(last, PLUS | MINUS) || !start_expr {
                        break;
                    }
                    self.digest_storage.drop_tokens(1);
                }
                self.add_generic_value();
            }
            y::LEX_HOSTNAME | y::TEXT_STRING | y::NCHAR_STRING | y::PARAM_MARKER => self.add_generic_value(),
            CLOSE => {
                let (one, list) = match self.peek_last_tokens() {
                    [TOK_GENERIC_VALUE, OPEN] => (TOK_ROW_SINGLE_VALUE, TOK_ROW_SINGLE_VALUE_LIST),
                    [TOK_GENERIC_VALUE_LIST, OPEN] => (TOK_ROW_MULTIPLE_VALUE, TOK_ROW_MULTIPLE_VALUE_LIST),
                    _ => return self.digest_storage.store_token(CLOSE),
                };
                self.digest_storage.drop_tokens(2);
                token = one;
                let [last, before] = self.peek_last_tokens();
                if (before == one || before == list) && last == COMMA {
                    self.digest_storage.drop_tokens(2);
                    token = list;
                } else if last == y::IN_SYM {
                    self.digest_storage.drop_tokens(1);
                    token = TOK_IN_GENERIC_VALUE_EXPRESSION;
                }
                self.digest_storage.store_token(token);
            }
            y::IDENT | y::IDENT_QUOTED | TOK_IDENT_AT => {
                // The scanner tells one from the other by the character set.
                if token != TOK_IDENT_AT {
                    token = TOK_IDENT;
                }
                self.digest_storage.store_token_identifier(token, name);
                self.last_peekable_index = self.digest_storage.token_array.len();
            }
            0 => {
                let end = self.digest_storage.token_array.len();
                if end >= SIZE_OF_A_TOKEN && self.digest_storage.read_token(end - SIZE_OF_A_TOKEN) == Some(SEMICOLON) {
                    self.digest_storage.drop_tokens(1);
                }
            }
            _ => self.digest_storage.store_token(token),
        }
    }

    fn add_generic_value(&mut self) {
        let mut token = TOK_GENERIC_VALUE;
        if let [COMMA, TOK_GENERIC_VALUE | TOK_GENERIC_VALUE_LIST] = self.peek_last_tokens() {
            self.digest_storage.drop_tokens(2);
            token = TOK_GENERIC_VALUE_LIST;
        }
        self.digest_storage.store_token(token);
    }

    /// `digest_reduce_token`: the parser has seen that `token_right`, the last token or the one before it, is a value.
    pub fn reduce_token(&mut self, token_left: u32, token_right: u32) {
        if self.digest_storage.full {
            return;
        }
        let [last] = self.peek_last_tokens();
        let token_to_push = (last != token_right).then_some(last);
        self.digest_storage
            .drop_tokens(1 + usize::from(token_to_push.is_some()));
        self.digest_storage.store_token(token_left);
        if let [TOK_GENERIC_VALUE, COMMA, TOK_GENERIC_VALUE | TOK_GENERIC_VALUE_LIST] = self.peek_last_tokens() {
            self.digest_storage.drop_tokens(3);
            self.digest_storage.store_token(TOK_GENERIC_VALUE_LIST);
        }
        if let Some(token) = token_to_push {
            self.digest_storage.store_token(token);
        }
    }

    /// `digest_adjust_by_numeric_column_token`: a number in ORDER BY and GROUP BY is a column, no value.
    pub fn adjust_by_numeric_column_token(&mut self, value: u64) {
        let Some(value) = u32::try_from(value).ok().filter(|&value| value != 0) else {
            return;
        };
        if self.digest_storage.full {
            return;
        }
        // The token behind the number may have been read already.
        let after = match self.peek_last_tokens() {
            [TOK_GENERIC_VALUE, y::BY | OPEN | COMMA, _] => {
                self.digest_storage.drop_tokens(1);
                [None, None]
            }
            [after, TOK_GENERIC_VALUE, y::BY | OPEN | COMMA] => {
                self.digest_storage.drop_tokens(2);
                [Some(after), None]
            }
            // `(1)` was made one token.
            [TOK_ROW_SINGLE_VALUE, y::ROLLUP_SYM | y::CUBE_SYM, _] => {
                self.digest_storage.drop_tokens(1);
                self.digest_storage.store_token(OPEN);
                [Some(CLOSE), None]
            }
            [after, TOK_ROW_SINGLE_VALUE, y::ROLLUP_SYM | y::CUBE_SYM] => {
                self.digest_storage.drop_tokens(2);
                self.digest_storage.store_token(OPEN);
                [Some(CLOSE), Some(after)]
            }
            _ => return,
        };
        self.digest_storage.store_by_numeric_column_token(value);
        self.last_peekable_index = self.digest_storage.token_array.len();
        for after in after.into_iter().flatten() {
            self.digest_storage.store_token(after);
        }
    }

    /// `Hint_scanner::add_hint_token_digest`. `is_first`: no hint was before it in the comment.
    pub(crate) fn add_hint_token(&mut self, token: u32, name: &[u8], is_first: bool, is_before_at: bool) {
        match token {
            0 | h::HINT_ERROR => return,
            h::HINT_CLOSE => {
                if !is_first {
                    self.add_token(TOK_HINT_COMMENT_CLOSE, name);
                }
                return;
            }
            _ if is_first => self.add_token(TOK_HINT_COMMENT_OPEN, name),
            _ => {}
        }
        match token {
            h::HINT_ARG_NUMBER | h::HINT_ARG_FLOATING_POINT_NUMBER | h::HINT_IDENT_OR_NUMBER_WITH_SCALE => {
                self.add_token(y::NUM, name);
            }
            h::HINT_ARG_IDENT => self.add_token(if is_before_at { TOK_IDENT_AT } else { y::IDENT }, name),
            h::HINT_ARG_QB_NAME => {
                self.add_token(b'@' as u32, name);
                self.add_token(y::IDENT, name);
            }
            h::HINT_ARG_TEXT => self.add_token(y::TEXT_STRING, name),
            _ => self.add_token(token, name),
        }
    }
}
