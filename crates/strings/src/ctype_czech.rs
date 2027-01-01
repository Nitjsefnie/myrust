// Copyright (c) 1998, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, strings/ctype-czech.cc and strings/ctype-win1250ch.cc.

//! `latin2_czech_cs` and `cp1250_czech_cs`: a string is compared in passes, letters first, then accents, then case, and "ch" is
//! one letter behind 'h'.

use crate::charset_info::*;
use crate::charset_list::{CZECH, WIN1250CH};
use crate::ctype_simple::skip_trailing_space;

/// The next weight of a string; 0 at its end.
trait Passes<'a>: Sized {
    fn new(s: &'a [u8]) -> Self;
    fn next(&mut self) -> u8;
    fn pass(&self) -> usize;
}

/// The letters that begin with c: each with its weight in every pass. 255 in the tables leads here.
fn double<const N: usize>(s: &[u8], doubles: &[(&[u8], [u8; N]); 5], pass: usize) -> Option<(usize, u8)> {
    let (word, weights) = doubles.iter().find(|(word, _)| s.starts_with(word))?;
    Some((word.len(), weights[pass]))
}

/// `NEXT_CMP_VALUE` of `latin2_czech_cs`: four passes, the first two of them word by word.
struct Latin2<'a> {
    s: &'a [u8],
    p: usize,
    store: usize,
    pass: usize,
}

impl<'a> Passes<'a> for Latin2<'a> {
    fn new(s: &'a [u8]) -> Self {
        Self {
            s,
            p: 0,
            store: 0,
            pass: 0,
        }
    }

    fn pass(&self) -> usize {
        self.pass
    }

    fn next(&mut self) -> u8 {
        const DOUBLES: [(&[u8], [u8; 4]); 5] = [
            (b"ch", [0o14, 0o31, 0o57, 0o57]),
            (b"Ch", [0o14, 0o31, 0o60, 0o60]),
            (b"CH", [0o14, 0o31, 0o61, 0o61]),
            (b"c", [0o5, 0o12, 0o21, 0o21]),
            (b"C", [0o5, 0o12, 0o22, 0o22]),
        ];
        loop {
            let table = CZECH[self.pass];
            let Some(&c) = self.s.get(self.p) else {
                if self.pass == 3 {
                    return 0;
                }
                self.p = if self.pass == 0 { self.store } else { 0 };
                self.pass += 1;
                return 1;
            };
            match table[c as usize] {
                0 => self.p += 1,
                2 => {
                    self.p += 1;
                    let blanks = self.s[self.p..].iter().take_while(|&&c| table[c as usize] == 2);
                    let runner = self.p + blanks.count();
                    if runner == self.s.len() || self.pass <= 2 {
                        self.p = runner;
                    }
                    if self.p == self.s.len() {
                        continue;
                    }
                    if self.pass <= 1 {
                        self.pass = 1 - self.pass;
                        std::mem::swap(&mut self.p, &mut self.store);
                    }
                    return 2;
                }
                255 => {
                    let (len, weight) = double(&self.s[self.p..], &DOUBLES, self.pass).unwrap_or((1, 255));
                    self.p += len;
                    return weight;
                }
                weight => {
                    self.p += 1;
                    return weight;
                }
            }
        }
    }
}

/// `NEXT_CMP_VALUE` of `cp1250_czech_cs`: two passes
struct Cp1250<'a> {
    s: &'a [u8],
    p: usize,
    pass: usize,
}

impl<'a> Passes<'a> for Cp1250<'a> {
    fn new(s: &'a [u8]) -> Self {
        Self { s, p: 0, pass: 0 }
    }

    fn pass(&self) -> usize {
        self.pass
    }

    fn next(&mut self) -> u8 {
        const DOUBLES: [(&[u8], [u8; 2]); 5] = [
            (b"ch", [0xAD, 3]),
            (b"c", [0xA6, 2]),
            (b"Ch", [0xAD, 2]),
            (b"CH", [0xAD, 1]),
            (b"C", [0xA6, 1]),
        ];
        if self.p == self.s.len() {
            if self.pass != 0 || self.s.is_empty() {
                return 0;
            }
            (self.p, self.pass) = (0, 1);
        }
        let weight = WIN1250CH[self.pass][self.s[self.p] as usize];
        let (len, weight) = match weight {
            255 => double(&self.s[self.p..], &DOUBLES, self.pass).unwrap_or((1, 255)),
            weight => (1, weight),
        };
        self.p += len;
        weight
    }
}

fn compare<'a, P: Passes<'a>>(s: &'a [u8], t: &'a [u8]) -> i32 {
    let (mut s, mut t) = (P::new(s), P::new(t));
    loop {
        match (s.next(), t.next()) {
            (a, b) if a != b => return i32::from(a) - i32::from(b),
            (0, _) => return 0,
            _ => {}
        }
    }
}

fn is_latin2(cs: &CharsetInfo) -> bool {
    cs.coll == CollationHandler::Latin2CzechCi
}

pub(crate) fn my_strnncoll_czech(cs: &CharsetInfo, s: &[u8], t: &[u8], t_is_prefix: bool) -> i32 {
    let s = if t_is_prefix { &s[..s.len().min(t.len())] } else { s };
    if is_latin2(cs) {
        compare::<Latin2>(s, t)
    } else {
        compare::<Cp1250>(s, t)
    }
}

pub(crate) fn my_strnncollsp_czech(cs: &CharsetInfo, s: &[u8], t: &[u8]) -> i32 {
    my_strnncoll_czech(cs, skip_trailing_space(s), skip_trailing_space(t), false)
}

pub(crate) fn my_strnxfrm_czech(cs: &CharsetInfo, dst: &mut [u8], src: &[u8], flags: u32) -> usize {
    let passes = if flags & 15 == 0 { 15 } else { flags & 15 };
    let (len, pad) = if is_latin2(cs) {
        // The 0 at the end is a weight too.
        (write_weights(Latin2::new(src), dst, passes, true), b' ')
    } else {
        (write_weights(Cp1250::new(src), dst, passes, false), 0)
    };
    if flags & MY_STRXFRM_PAD_TO_MAXLEN == 0 {
        return len;
    }
    dst[len..].fill(pad);
    dst.len()
}

fn write_weights<'a, P: Passes<'a>>(mut weights: P, dst: &mut [u8], passes: u32, with_zero: bool) -> usize {
    let mut len = 0;
    loop {
        let pass_before = weights.pass();
        let weight = weights.next();
        if weight == 0 && !with_zero || len == dst.len() {
            return len;
        }
        // What separates two passes belongs to the one before; the second table decides for itself.
        let pass = if with_zero { pass_before } else { weights.pass() };
        if passes & 1 << pass != 0 {
            dst[len] = weight;
            len += 1;
        }
        if weight == 0 {
            return len;
        }
    }
}

/// `my_like_range_czech`, `my_like_range_win1250ch`; the second one gives no range if the pattern begins with nothing but spaces.
pub(crate) fn my_like_range_czech(
    cs: &CharsetInfo,
    ptr: &[u8],
    (escape, w_one, w_many): (u8, u8, u8),
    min_str: &mut [u8],
    max_str: &mut [u8],
) -> Option<(usize, usize)> {
    let (mut p, mut out, mut has_only_spaces) = (0, 0, true);
    while p < ptr.len() && out < min_str.len() {
        let is_escape = ptr[p] == escape && p + 1 < ptr.len();
        if !is_escape && (ptr[p] == w_one || ptr[p] == w_many) {
            break;
        }
        p += usize::from(is_escape);
        let c = ptr[p];
        if is_latin2(cs) {
            match CZECH[0][c as usize] {
                0 => {
                    p += 1;
                    continue;
                }
                1 | 2 | 255 => break,
                _ => {}
            }
        }
        has_only_spaces &= c == b' ';
        min_str[out] = c;
        max_str[out] = if is_latin2(cs) { c } else { WIN1250CH[2][c as usize] };
        (p, out) = (p + 1, out + 1);
    }
    min_str[out..].fill(b' ');
    max_str[out..].fill(if is_latin2(cs) { b'9' } else { 0xFF });
    (is_latin2(cs) || !has_only_spaces).then_some((min_str.len(), max_str.len()))
}
