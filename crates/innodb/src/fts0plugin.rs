// Copyright (c) 2013, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/innobase/fts/fts0plugin.cc, storage/innobase/include/fts0tokenize.h,
// plugin/fulltext/ngram_parser/plugin_ngram.cc.
//! Parsers that take the place of InnoDB's own: the one that cuts texts without spaces into n characters each.

use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

use strings::CharsetInfo;

use crate::fts0types::*;

/// `ngram_token_size`
pub static ngram_token_size: AtomicU64 = AtomicU64::new(2);

/// `enum_ftparser_mode`
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ftparser_mode {
    SIMPLE,
    WITH_STOPWORDS,
    FULL_BOOLEAN_INFO,
}

/// `enum_ft_token_type`
#[derive(Clone, Copy, PartialEq, Eq, Default, Debug)]
pub enum ft_token_type {
    #[default]
    EOF,
    WORD,
    LEFT_PAREN,
    RIGHT_PAREN,
}

/// `MYSQL_FTPARSER_BOOLEAN_INFO`
#[derive(Clone, Copy, Default, Debug)]
pub struct ft_boolean_info {
    pub typ: ft_token_type,
    pub yesno: i32,
    pub weight_adjust: i32,
    pub wasign: bool,
    pub trunc: bool,
    pub position: usize,
    pub prev: u8,
    pub quot: bool,
}

impl ft_boolean_info {
    fn word() -> Self {
        ft_boolean_info {
            typ: ft_token_type::WORD,
            prev: b' ',
            ..Default::default()
        }
    }
}

/// `mysql_add_word`. True: no more of them.
pub type ft_add_word<'a> = dyn FnMut(&[u8], &mut ft_boolean_info) -> bool + 'a;

/// `fts_get_word`: the next word or sign of a boolean query, from `at` on
fn fts_get_word<'a>(cs: &CharsetInfo, s: &'a [u8], at: &mut usize, info: &mut ft_boolean_info) -> &'a [u8] {
    let mut doc = *at;
    let unset = |info: &mut ft_boolean_info| {
        (info.yesno, info.weight_adjust, info.wasign) = (i32::from(info.quot), 0, false);
    };
    unset(info);
    info.typ = ft_token_type::EOF;
    if doc < s.len() {
        while doc < s.len() {
            let (mbl, ctype) = next_char(cs, &s[doc..]);
            let c = s[doc];
            if true_word_char(ctype, c) {
                break;
            }
            if c == b'"' && info.quot {
                *at = doc + 1;
                info.typ = ft_token_type::RIGHT_PAREN;
                return &[];
            }
            if !info.quot {
                if matches!(c, b'(' | b')' | b'"') {
                    *at = doc + 1;
                    info.quot = c == b'"';
                    info.typ = match c {
                        b')' => ft_token_type::RIGHT_PAREN,
                        _ => ft_token_type::LEFT_PAREN,
                    };
                    return &[];
                }
                if info.prev == b' ' {
                    let is_sign = match c {
                        b'+' => (info.yesno = 1, true).1,
                        b' ' => (info.yesno = 0, true).1,
                        b'-' => (info.yesno = -1, true).1,
                        b'>' => (info.weight_adjust += 1, true).1,
                        b'<' => (info.weight_adjust -= 1, true).1,
                        b'~' => (info.wasign = !info.wasign, true).1,
                        _ => false,
                    };
                    if is_sign {
                        doc += mbl;
                        continue;
                    }
                }
            }
            info.prev = c;
            unset(info);
            doc += mbl;
        }
        let start = doc.min(s.len());
        doc = start;
        while doc < s.len() {
            let (mbl, ctype) = next_char(cs, &s[doc..]);
            if !true_word_char(ctype, s[doc]) {
                break;
            }
            doc += mbl;
        }
        doc = doc.min(s.len());
        info.prev = b'A';
        let word = &s[start..doc];
        info.trunc = s.get(doc) == Some(&b'*');
        *at = doc + usize::from(info.trunc);
        info.typ = ft_token_type::WORD;
        return word;
    }
    if info.quot {
        info.typ = ft_token_type::RIGHT_PAREN;
    }
    &[]
}

/// `ngram_parse`
fn ngram_parse(
    cs: &CharsetInfo,
    doc: &[u8],
    mode: ftparser_mode,
    info: &mut ft_boolean_info,
    add: &mut ft_add_word,
) -> bool {
    let size = ngram_token_size.load(Relaxed);
    let (mut start, mut next, mut n_chars, mut is_first) = (0, 0, 0, true);
    while next < doc.len() {
        let char_len = mbcharlen_ptr(cs, &doc[next..]);
        if char_len == 0 || next + char_len > doc.len() {
            break;
        }
        let c = doc[next];
        if char_len == 1 && (c == b' ' || !true_word_char(next_char(cs, &doc[next..]).1, c)) {
            start = next + 1;
            next = start;
            n_chars = 0;
            continue;
        }
        next += char_len;
        n_chars += 1;
        if n_chars == size {
            info.position = start;
            if add(&doc[start..next], info) {
                return true;
            }
            start += mbcharlen_ptr(cs, &doc[start..]);
            n_chars = size - 1;
            is_first = false;
        }
    }
    // What is shorter than a token is looked for as it is.
    mode != ftparser_mode::SIMPLE && n_chars > 0 && is_first && add(&doc[start..next], info)
}

/// `ngram_term_convert`: a word of a query is the phrase of its tokens.
fn ngram_term_convert(cs: &CharsetInfo, token: &[u8], info: &mut ft_boolean_info, add: &mut ft_add_word) -> bool {
    let (mut at, mut size) = (0, 0);
    while at < token.len() {
        at += mbcharlen_ptr(cs, &token[at..]).max(1);
        size += 1;
    }
    if info.trunc && size < ngram_token_size.load(Relaxed) {
        return add(token, info);
    }
    (info.typ, info.quot) = (ft_token_type::LEFT_PAREN, true);
    let mut of_token = ft_boolean_info::word();
    if add(&[], info) || ngram_parse(cs, token, ftparser_mode::FULL_BOOLEAN_INFO, &mut of_token, add) {
        return true;
    }
    info.typ = ft_token_type::RIGHT_PAREN;
    let done = add(&[], info);
    (info.typ, info.quot) = (ft_token_type::WORD, false);
    done
}

/// `st_mysql_ftparser::parse`. True: a word was refused.
pub fn fts_parser_parse(
    parser: fts_parser_t,
    cs: &CharsetInfo,
    doc: &[u8],
    mode: ftparser_mode,
    add: &mut ft_add_word,
) -> bool {
    let fts_parser_t::Ngram = parser;
    let mut info = ft_boolean_info::word();
    if mode != ftparser_mode::FULL_BOOLEAN_INFO {
        return ngram_parse(cs, doc, mode, &mut info, add);
    }
    let mut at = 0;
    loop {
        let word = fts_get_word(cs, doc, &mut at, &mut info);
        let refused = match (info.typ, info.quot) {
            (ft_token_type::EOF, _) => return false,
            (ft_token_type::WORD, true) => ngram_parse(cs, word, mode, &mut info, add),
            (ft_token_type::WORD, false) => ngram_term_convert(cs, word, &mut info, add),
            _ => add(word, &mut info),
        };
        if refused {
            return true;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tokens(text: &str, mode: ftparser_mode) -> String {
        let cs = strings::find_by_name(b"utf8mb4_0900_ai_ci").unwrap();
        let mut out = Vec::new();
        fts_parser_parse(fts_parser_t::Ngram, cs, text.as_bytes(), mode, &mut |w, info| {
            out.push(match info.typ {
                ft_token_type::LEFT_PAREN => "(".into(),
                ft_token_type::RIGHT_PAREN => {
                    info.quot = false;
                    ")".into()
                }
                _ => String::from_utf8_lossy(w).into_owned(),
            });
            false
        });
        out.join(" ")
    }

    #[test]
    fn two_characters_each() {
        assert_eq!(tokens("abc d 数据库", ftparser_mode::SIMPLE), "ab bc 数据 据库");
        assert_eq!(tokens("+abc -d*", ftparser_mode::FULL_BOOLEAN_INFO), "( ab bc ) d");
        assert_eq!(tokens("\"ab cd\"", ftparser_mode::FULL_BOOLEAN_INFO), "( ab cd )");
    }
}
