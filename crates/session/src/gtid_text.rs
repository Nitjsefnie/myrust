// Copyright (c) 2011, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/rpl_gtid_set.cc (is_valid), sql/rpl_gtid_specification.cc, sql/rpl_gtid_misc.cc,
// libs/mysql/gtid/tag.cpp.

//! Whether a text is a set of GTIDs or a value of `gtid_next`. What the sets hold is the binary log's.

use crate::uuid;

const UUID_LENGTH: usize = 36;
const TAG_MAX_LENGTH: usize = 32;

struct Text<'a>(&'a [u8]);

impl<'a> Text<'a> {
    fn skip_whitespace(&mut self) {
        self.0 = self.0.trim_ascii_start();
    }

    fn take(&mut self, c: u8) -> bool {
        match self.0.strip_prefix(&[c]) {
            Some(rest) => {
                self.0 = rest;
                true
            }
            None => false,
        }
    }

    fn uuid(&mut self) -> bool {
        match self.0.split_at_checked(UUID_LENGTH) {
            Some((id, rest)) if uuid::is_valid(id) => {
                self.0 = rest;
                true
            }
            _ => false,
        }
    }

    /// `Tag::from_cstring`: a letter or `_`, then letters, digits and `_`, 32 at most.
    fn tag(&mut self) -> bool {
        let word = |c: &&u8| c.is_ascii_alphanumeric() || **c == b'_';
        let len = self.0.iter().take_while(word).count();
        if self.0.first().is_none_or(u8::is_ascii_digit) || !(1..=TAG_MAX_LENGTH).contains(&len) {
            return false;
        }
        self.0 = &self.0[len..];
        true
    }

    /// `parse_gno`
    fn gno(&mut self) -> Option<u64> {
        self.skip_whitespace();
        let len = self.0.iter().take_while(|c| c.is_ascii_digit()).count();
        let number = std::str::from_utf8(&self.0[..len]).ok()?.parse().ok()?;
        self.0 = &self.0[len..];
        (number < i64::MAX as u64).then_some(number)
    }
}

/// `Gtid_set::is_valid`
pub fn is_valid_gtid_set(text: &[u8]) -> bool {
    let mut s = Text(text);
    s.skip_whitespace();
    s.take(b'+');
    s.skip_whitespace();
    loop {
        while s.take(b',') {
            s.skip_whitespace();
        }
        if s.0.is_empty() {
            return true;
        }
        if !s.uuid() {
            return false;
        }
        s.skip_whitespace();
        while s.take(b':') {
            s.skip_whitespace();
            if s.tag() {
                s.skip_whitespace();
                continue;
            }
            if s.gno().is_none_or(|n| n == 0) {
                return false;
            }
            s.skip_whitespace();
            if s.take(b'-') {
                if s.gno().is_none() {
                    return false;
                }
                s.skip_whitespace();
            }
        }
        if !s.0.starts_with(b",") {
            return s.0.is_empty();
        }
    }
}

/// `Gtid_specification::parse`: `Some(true)` for one with a tag, `None` when it is malformed.
pub fn gtid_specification_is_tagged(text: &[u8]) -> Option<bool> {
    if text.eq_ignore_ascii_case(b"AUTOMATIC") || text.eq_ignore_ascii_case(b"ANONYMOUS") {
        return Some(false);
    }
    let automatic = b"AUTOMATIC";
    if text.len() > automatic.len() && text[..automatic.len()].eq_ignore_ascii_case(automatic) {
        let mut s = Text(&text[automatic.len()..]);
        s.skip_whitespace();
        let tagged = s.take(b':') && {
            s.skip_whitespace();
            s.tag()
        };
        s.skip_whitespace();
        return (tagged && s.0.is_empty()).then_some(true);
    }
    let mut s = Text(text);
    s.skip_whitespace();
    if !s.uuid() {
        return None;
    }
    s.skip_whitespace();
    if !s.take(b':') {
        return None;
    }
    s.skip_whitespace();
    let tagged = s.tag();
    if tagged {
        s.skip_whitespace();
        if !s.take(b':') {
            return None;
        }
    }
    s.gno().filter(|&n| n > 0)?;
    s.skip_whitespace();
    s.0.is_empty().then_some(tagged)
}
