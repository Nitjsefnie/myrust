// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, mysys/mf_wcomp.cc, sql/auth/sql_auth_cache.cc (wild_case_compare).

const WILD_PREFIX: u8 = b'\\';
const WILD_ONE: u8 = b'_';
const WILD_MANY: u8 = b'%';

/// `!wild_compare`: whether `s` fits the pattern. With `str_is_pattern` it is a pattern itself, which has to be as narrow.
pub fn wild_compare(s: &[u8], wild: &[u8], str_is_pattern: bool) -> bool {
    let (mut s, mut w) = (s, wild);
    let skip_many = |s: &mut &[u8]| {
        while str_is_pattern && s.first() == Some(&WILD_MANY) {
            *s = &s[1..];
        }
    };
    while !w.is_empty() {
        while let [c, rest @ ..] = w
            && *c != WILD_MANY
            && *c != WILD_ONE
        {
            w = rest;
            let mut c = *c;
            if c == WILD_PREFIX && !w.is_empty() {
                if str_is_pattern && !s.is_empty() {
                    if s[0] != WILD_PREFIX {
                        return false;
                    }
                    s = &s[1..];
                }
                c = w[0];
                w = &w[1..];
            }
            if s.first() != Some(&c) {
                return false;
            }
            s = &s[1..];
        }
        let Some((&c, rest)) = w.split_first() else {
            return s.is_empty();
        };
        w = rest;
        if c == WILD_ONE {
            if s.is_empty() || str_is_pattern && s[0] == WILD_MANY {
                return false;
            }
            let one = s[0];
            s = &s[1..];
            if one == WILD_PREFIX && str_is_pattern {
                s = s.get(1..).unwrap_or_default();
            }
            continue;
        }
        skip_many(&mut s);
        while let [c @ (WILD_MANY | WILD_ONE), rest @ ..] = w {
            w = rest;
            if *c == WILD_MANY {
                skip_many(&mut s);
            } else if str_is_pattern && s.len() > 1 && s[0] == WILD_PREFIX {
                s = &s[2..];
            } else if s.is_empty() {
                return false;
            }
        }
        let Some(&first) = w.first() else { return true };
        let cmp = match first {
            WILD_PREFIX if w.len() > 1 && !str_is_pattern => w[1],
            c => c,
        };
        return (0..s.len()).any(|i| s[i] == cmp && wild_compare(&s[i..], w, str_is_pattern));
    }
    s.is_empty()
}

/// `!wild_case_compare`: whether a host fits a pattern of hosts.
pub fn wild_case_compare(s: &[u8], wild: &[u8]) -> bool {
    if s.is_empty() {
        return wild == [WILD_MANY];
    }
    let (mut s, mut w) = (s, wild);
    while !w.is_empty() && !s.is_empty() {
        while let [c, rest @ ..] = w
            && !matches!(*c, WILD_MANY | WILD_ONE)
            && !s.is_empty()
        {
            let mut c = *c;
            w = rest;
            if c == WILD_PREFIX && !w.is_empty() {
                c = w[0];
                w = &w[1..];
            }
            if !c.eq_ignore_ascii_case(&s[0]) {
                return false;
            }
            s = &s[1..];
        }
        if w.is_empty() {
            return s.is_empty();
        }
        if s.is_empty() {
            return w == [WILD_MANY];
        }
        let c = w[0];
        w = &w[1..];
        if c == WILD_ONE {
            s = &s[1..];
            if s.is_empty() {
                return w.is_empty();
            }
            continue;
        }
        let Some(&first) = w.first() else { return true };
        let wanted = match first {
            WILD_MANY | WILD_ONE => None,
            WILD_PREFIX if w.len() > 1 => Some(w[1]),
            c => Some(c),
        };
        return (0..s.len())
            .any(|i| wanted.is_none_or(|c| s[i].eq_ignore_ascii_case(&c)) && wild_case_compare(&s[i..], w));
    }
    s.is_empty()
}

#[test]
fn patterns() {
    for (s, w, fits) in [
        ("test", "test", true),
        ("test_1", "test\\_%", true),
        ("testa1", "test\\_%", false),
        ("testa1", "test_%", true),
        ("abc", "%c", true),
        ("abcd", "%c", false),
        ("", "%", true),
        ("a", "_%", true),
        ("", "_%", false),
    ] {
        assert_eq!(wild_compare(s.as_bytes(), w.as_bytes(), false), fits, "{s} {w}");
        // This one of the two wants a character for a `%` behind a `_`.
        let fits = fits && w != "_%";
        assert_eq!(
            wild_case_compare(s.to_uppercase().as_bytes(), w.as_bytes()),
            fits,
            "{s} {w}"
        );
    }
    // A grant on a pattern covers a narrower one.
    assert!(wild_compare(b"test\\_a%", b"test\\_%", true));
    assert!(!wild_compare(b"%", b"test%", true));
}
