// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, strings/ctype-utf8.cc (my_charset_filename).

//! The character set of names in the file system: letters and digits of ASCII stand for themselves, a letter of another
//! alphabet is `@` and two characters, everything else `@` and four hexadecimal digits.

use crate::charset_info::*;

const MY_FILENAME_ESCAPE: u8 = b'@';

/// `touni`: the character of each short form, 0 where there is none.
static TOUNI: &[u8] = include_bytes!("filename.bin");

/// `filename_safe_char`; zero too.
fn is_safe(c: u32) -> bool {
    c < 128 && (c == 0 || c as u8 == b'_' || (c as u8).is_ascii_alphanumeric())
}

fn touni(code: usize) -> u32 {
    TOUNI
        .get(code * 2..code * 2 + 2)
        .map_or(0, |b| u16::from_le_bytes([b[0], b[1]]).into())
}

/// The letters that `uni_…` has: those of `touni` but for the last one.
fn short_form(wc: u32) -> Option<usize> {
    let table = matches!(wc, 0xC0..=0x5FF | 0x1E00..=0x1FFF | 0x2160..=0x217F | 0x24B0..=0x24EF | 0xFF20..=0xFF5F);
    if !table || wc == 0x1FF4 {
        return None;
    }
    (0..TOUNI.len() / 2).find(|&code| touni(code) == wc)
}

/// `my_mb_wc_filename`
pub(crate) fn my_mb_wc_filename(s: &[u8]) -> (i32, u32) {
    let Some(&first) = s.first() else {
        return (MY_CS_TOOSMALL, 0);
    };
    if is_safe(first.into()) {
        return (1, first.into());
    }
    if first != MY_FILENAME_ESCAPE {
        return (MY_CS_ILSEQ, 0);
    }
    let [_, byte1, byte2, rest @ ..] = s else {
        return (MY_CS_TOOSMALL3, 0);
    };
    if *byte1 == 0 {
        return (MY_CS_ILSEQ, 0);
    }
    if (0x30..=0x7F).contains(byte1) && (0x30..=0x7F).contains(byte2) {
        let wc = touni((*byte1 as usize - 0x30) * 80 + *byte2 as usize - 0x30);
        if wc != 0 {
            return (3, wc);
        }
        if (*byte1, *byte2) == (b'@', b'@') {
            return (3, 0);
        }
    }
    if rest.is_empty() {
        return (MY_CS_TOOSMALL4, 0);
    }
    // MySQL reads the zero behind a string that ends too early here.
    let digits = s
        .get(1..5)
        .and_then(|d| d.iter().try_fold(0, |n, &c| Some(n << 4 | char::from(c).to_digit(16)?)));
    digits.map_or((MY_CS_ILSEQ, 0), |wc| (5, wc))
}

/// `my_wc_mb_filename`
pub(crate) fn my_wc_mb_filename(wc: u32, s: &mut [u8]) -> i32 {
    if s.is_empty() {
        return MY_CS_TOOSMALL;
    }
    if is_safe(wc) {
        s[0] = wc as u8;
        return 1;
    }
    if s.len() < 3 {
        return MY_CS_TOOSMALL3;
    }
    s[0] = MY_FILENAME_ESCAPE;
    if let Some(code) = short_form(wc) {
        (s[1], s[2]) = ((code / 80) as u8 + 0x30, (code % 80) as u8 + 0x30);
        return 3;
    }
    // One byte more than it needs, as MySQL counts from behind the `@`.
    if s.len() < 6 {
        return MY_CS_TOOSMALL5;
    }
    for (i, to) in s[1..5].iter_mut().enumerate() {
        *to = b"0123456789abcdef"[(wc >> (12 - 4 * i)) as usize & 15];
    }
    5
}
