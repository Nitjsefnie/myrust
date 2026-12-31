// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/innobase/handler/ha_innodb.cc.

//! The server's collations as InnoDB asks for them.

use innodb::rem0cmp::Charsets;
use std::cmp::Ordering;
use strings::{CharsetInfo, find_by_id, my_charset_bin};

struct Server;

fn charset(coll: u32) -> &'static CharsetInfo {
    find_by_id(coll).unwrap_or(my_charset_bin)
}

impl Charsets for Server {
    fn cset_width(&self, coll: u32) -> (u8, u8) {
        match find_by_id(coll) {
            Some(cs) => (cs.mbminlen as u8, cs.mbmaxlen as u8),
            None => (0, 0),
        }
    }

    fn compare(&self, coll: u32, a: &[u8], b: &[u8]) -> Ordering {
        charset(coll).strnncollsp(a, b).cmp(&0)
    }

    fn no_pad(&self, coll: u32) -> bool {
        charset(coll).pad_attribute == strings::Pad::NoPad
    }

    /// `innobase_get_at_most_n_mbchars`
    fn at_most_n_mbchars(&self, coll: u32, n_chars: usize, prefix_len: usize, s: &[u8]) -> usize {
        let cs = charset(coll);
        if cs.mbmaxlen > 1 {
            cs.charpos(s, n_chars).min(s.len())
        } else {
            prefix_len.min(s.len())
        }
    }
}

/// Once, before the first table.
pub fn charsets_init() {
    innodb::rem0cmp::charsets_init(Box::new(Server));
}
