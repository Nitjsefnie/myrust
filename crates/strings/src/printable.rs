// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql-common/sql_string.cc.

//! Strings as they are shown: in the text of a statement, and in a message.

use crate::{CharsetInfo, SqlString};

impl SqlString {
    /// `String::print`: what stands between the quotes of a literal with this value.
    pub fn print(&self, out: &mut Vec<u8>) {
        for &c in self.as_bytes() {
            match c {
                b'\\' => out.extend_from_slice(b"\\\\"),
                0 => out.extend_from_slice(b"\\0"),
                b'\'' => out.extend_from_slice(b"\\'"),
                b'\n' => out.extend_from_slice(b"\\n"),
                b'\r' => out.extend_from_slice(b"\\r"),
                0x1a => out.extend_from_slice(b"\\Z"),
                _ => out.push(c),
            }
        }
    }
}

/// `convert_to_printable`: at most `to_len - 1` bytes, bytes beyond printable ASCII as `\xXX`, and `...` where something is left out.
/// `nbytes` of the string are looked at, all when it is 0.
pub fn convert_to_printable(to_len: usize, from: &[u8], from_cs: &CharsetInfo, nbytes: usize) -> Vec<u8> {
    let room = to_len - 1;
    let looked_at = if nbytes == 0 {
        from
    } else {
        &from[..from.len().min(nbytes)]
    };
    let mut to = Vec::with_capacity(room);
    let (mut dots, mut read) = (0, 0);
    for &c in looked_at {
        if to.len() == room {
            break;
        }
        if (0x20..=0x7f).contains(&c) && from_cs.mbminlen == 1 {
            to.push(c);
        } else if room - to.len() < 4 {
            break;
        } else {
            to.extend(format!("\\x{c:02X}").bytes());
        }
        read += 1;
        if room - to.len() >= 3 {
            dots = to.len();
        }
    }
    if read < from.len() {
        to.truncate(dots);
        to.extend_from_slice(b"...");
    }
    to
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::my_charset_latin1;

    #[test]
    fn what_does_not_fit_ends_in_dots() {
        let show = |s: &[u8], n| String::from_utf8(convert_to_printable(12, s, my_charset_latin1, n)).unwrap();
        assert_eq!(show(b"abc", 6), "abc");
        assert_eq!(show(b"abcdefgh", 6), "abcdef...");
        assert_eq!(show(b"a\xE9\xE9\xE9", 6), "a\\xE9...");
    }
}
