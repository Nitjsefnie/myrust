// Copyright (c) 2003, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, include/base64.h.

//! Base64 with a line break after each 76 characters.

const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// `base64_needed_encoded_length`, without the zero byte at the end that MySQL counts.
pub fn base64_encoded_length(length: u64) -> u64 {
    if length == 0 {
        return 0;
    }
    let chars = length.div_ceil(3) * 4;
    chars + (chars - 1) / 76
}

/// `base64_encode`
pub fn base64_encode(source: &[u8], out: &mut Vec<u8>) {
    for (i, part) in source.chunks(3).enumerate() {
        if i > 0 && i % 19 == 0 {
            out.push(b'\n');
        }
        let byte = |i: usize| part.get(i).map_or(0, |&b| b as usize);
        let bits = byte(0) << 16 | byte(1) << 8 | byte(2);
        let chars = [18, 12, 6, 0].map(|shift| TABLE[bits >> shift & 63]);
        out.extend_from_slice(&chars[..part.len() + 1]);
        out.extend(std::iter::repeat_n(b'=', 3 - part.len()));
    }
}

/// `base64_decode`: spaces do not count. `None`: something in it is no base64.
pub fn base64_decode(source: &[u8]) -> Option<Vec<u8>> {
    let is_space = |c: &u8| matches!(c, b' ' | b'\t'..=b'\r');
    let mut chars = source.iter().filter(|c| !is_space(c));
    let mut out = Vec::with_capacity(source.len() * 3 / 4);
    let (mut bits, mut state, mut mark) = (0usize, 0, 0);
    for &c in chars.by_ref() {
        let value = match TABLE.iter().position(|t| *t == c) {
            Some(value) if mark == 0 => value,
            None if c == b'=' && state >= 2 => {
                mark += 1;
                0
            }
            _ => return None,
        };
        bits = bits << 6 | value;
        state += 1;
        if state == 4 {
            out.extend_from_slice(&[(bits >> 16) as u8, (bits >> 8) as u8, bits as u8]);
            (bits, state) = (0, 0);
            if mark > 0 {
                out.truncate(out.len() - mark);
                break;
            }
        }
    }
    (state == 0 && chars.next().is_none()).then_some(out)
}
