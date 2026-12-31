// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, strings/ctype-latin1.cc.

//! `latin1_german2_ci`: 'ä' is sorted as "ae", 'ö' as "oe", 'ü' as "ue" and 'ß' as "ss". Reading and writing a character
//! is that of all 8-bit character sets.

use crate::charset_info::CharsetInfo;
use crate::ctype::my_strxfrm_pad;
use crate::ctype_simple::{compare_with_spaces, hash_add, skip_trailing_space};

/// `combo1map` and `combo2map`: the weight of a character, and that of the letter behind it, or 0.
fn combo(cs: &CharsetInfo, c: u8) -> (u8, u8) {
    match c {
        0xC4 | 0xE4 => (b'A', b'E'),
        0xD6 | 0xF6 => (b'O', b'E'),
        0xDC | 0xFC => (b'U', b'E'),
        0xDF => (b'S', b'S'),
        _ => (cs.sort_order()[c as usize], 0),
    }
}

/// Goes over the weights of a string.
struct Weights<'a> {
    cs: &'a CharsetInfo,
    s: &'a [u8],
    /// The second letter of the last character, if it is still to come.
    extend: u8,
}

impl Weights<'_> {
    fn next(&mut self) -> Option<u8> {
        if self.extend != 0 {
            return Some(std::mem::take(&mut self.extend));
        }
        let (&c, rest) = self.s.split_first()?;
        self.s = rest;
        let weight;
        (weight, self.extend) = combo(self.cs, c);
        Some(weight)
    }

    fn is_empty(&self) -> bool {
        self.s.is_empty() && self.extend == 0
    }
}

/// Goes over both strings while they are equal. What is left of them, or the result.
fn compare<'a>(cs: &'a CharsetInfo, a: &'a [u8], b: &'a [u8]) -> Result<[Weights<'a>; 2], i32> {
    let mut left = [a, b].map(|s| Weights { cs, s, extend: 0 });
    let [a, b] = &mut left;
    while !a.is_empty() && !b.is_empty() {
        if let (Some(x), Some(y)) = (a.next(), b.next())
            && x != y
        {
            return Err(x as i32 - y as i32);
        }
    }
    Ok(left)
}

pub(crate) fn my_strnncoll_latin1_de(cs: &CharsetInfo, a: &[u8], b: &[u8], b_is_prefix: bool) -> i32 {
    match compare(cs, a, b) {
        Err(result) => result,
        Ok([a, _]) if !a.is_empty() => !b_is_prefix as i32,
        Ok([_, b]) => -(!b.is_empty() as i32),
    }
}

pub(crate) fn my_strnncollsp_latin1_de(cs: &CharsetInfo, a: &[u8], b: &[u8]) -> i32 {
    match compare(cs, a, b) {
        Err(result) => result,
        Ok([a, _]) if a.extend != 0 => 1,
        Ok([_, b]) if b.extend != 0 => -1,
        Ok([a, b]) if a.s.is_empty() => compare_with_spaces(b.s, -1),
        Ok([a, _]) => compare_with_spaces(a.s, 1),
    }
}

pub(crate) fn my_strnxfrm_latin1_de(
    cs: &CharsetInfo,
    dst: &mut [u8],
    mut nweights: u32,
    src: &[u8],
    flags: u32,
) -> usize {
    let mut d = 0;
    for &c in src {
        if d == dst.len() || nweights == 0 {
            break;
        }
        nweights -= 1;
        let (first, second) = combo(cs, c);
        dst[d] = first;
        d += 1;
        if second != 0 && d < dst.len() {
            dst[d] = second;
            d += 1;
        }
    }
    my_strxfrm_pad(cs, dst, d, nweights, flags)
}

pub(crate) fn my_hash_sort_latin1_de(cs: &CharsetInfo, key: &[u8], nr1: &mut u64, nr2: &mut u64) {
    for &c in skip_trailing_space(key) {
        let (first, second) = combo(cs, c);
        hash_add(nr1, nr2, first as u64);
        if second != 0 {
            hash_add(nr1, nr2, second as u64);
        }
    }
}
