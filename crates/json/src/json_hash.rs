// Copyright (c) 2023, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql-common/json_hash.h, sql-common/json_hash.cc.

use crate::{JsonRef, JsonType};
use std::collections::HashSet;
use xxhash_rust::xxh3::Xxh3;

/// `Json_wrapper_hasher`
pub trait Hasher {
    fn add_character(&mut self, c: u8);
    fn add_string(&mut self, s: &[u8]);
    fn hash_value(&self) -> i64 {
        0
    }
    fn add_integer(&mut self, v: i64) {
        self.add_string(&v.to_le_bytes());
    }
    /// Both zeros are the same number.
    fn add_double(&mut self, v: f64) {
        if v == 0.0 {
            self.add_character(0);
        } else {
            self.add_string(&v.to_le_bytes());
        }
    }
}

/// `Json_wrapper_crc_hasher`
pub(crate) struct CrcHasher(pub(crate) u64);

impl Hasher for CrcHasher {
    fn add_character(&mut self, c: u8) {
        self.0 = (self.0 << 8).wrapping_add(c.into()).wrapping_add(self.0 >> 24);
    }
    fn add_string(&mut self, s: &[u8]) {
        s.iter().for_each(|&c| self.add_character(c));
    }
    fn hash_value(&self) -> i64 {
        self.0 as i64
    }
}

/// `Json_wrapper_xxh_hasher`
#[derive(Default)]
pub struct XxhHasher(Xxh3);

impl XxhHasher {
    pub fn digest(&self) -> u128 {
        self.0.digest128()
    }
}

impl Hasher for XxhHasher {
    fn add_character(&mut self, c: u8) {
        self.0.update(&[c]);
    }
    fn add_string(&mut self, s: &[u8]) {
        if s.is_empty() {
            self.add_character(0);
        } else {
            self.0.update(s);
        }
    }
}

/// `XXH128_hash_hex`
pub fn hash_hex(hash: u128) -> String {
    format!("{hash:032x}")
}

/// `calculate_etag_for_json`: `any_order` has the paths of the arrays whose order does not count, `path` is the one of this value.
pub fn calculate_etag_for_json(
    value: JsonRef,
    hasher: &mut XxhHasher,
    any_order: Option<&HashSet<String>>,
    path: &mut String,
) {
    let length = path.len();
    match value.json_type() {
        JsonType::Object => {
            hasher.add_character(5);
            for (key, value) in value.members() {
                hasher.add_string(key);
                path.push_str(".\"");
                path.push_str(&String::from_utf8_lossy(key));
                path.push('"');
                calculate_etag_for_json(value, hasher, any_order, path);
                path.truncate(length);
            }
        }
        JsonType::Array => {
            hasher.add_character(6);
            let elements = (0..value.length()).map(|i| value.at(i));
            if any_order.is_some_and(|paths| paths.contains(path)) {
                path.push_str("[*]");
                let mut sum = 0u128;
                for element in elements {
                    let mut own = XxhHasher::default();
                    calculate_etag_for_json(element, &mut own, any_order, path);
                    sum = sum.wrapping_add(own.digest());
                }
                path.truncate(length);
                hasher.add_integer(sum as i64);
                hasher.add_integer((sum >> 64) as i64);
            } else {
                for element in elements {
                    calculate_etag_for_json(element, hasher, None, path);
                }
            }
        }
        JsonType::Error => {}
        _ => value.hash(hasher),
    }
}
