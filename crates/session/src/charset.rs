// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, mysys/charset.cc, sql/mysqld.cc (get_old_charset_by_name), sql/sql_error.cc.

//! The names of the collations, which the character set variables need. What a collation does is in crate `strings`.

pub use crate::charset_tables::COLLATIONS;

#[derive(Debug, PartialEq, Eq)]
pub struct Collation {
    pub id: u16,
    pub csname: &'static str,
    pub name: &'static str,
    /// The default collation of its character set.
    pub primary: bool,
    pub mbminlen: u8,
}

/// The number of a collation; 0 is no collation, SQL's NULL.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct CollationId(pub u16);

pub const NO_COLLATION: CollationId = CollationId(0);
pub const UTF8MB3_GENERAL_CI: CollationId = CollationId(33);
pub const UTF8MB4_GENERAL_CI: CollationId = CollationId(45);
pub const BINARY: CollationId = CollationId(63);
pub const UTF8MB4_0900_AI_CI: CollationId = CollationId(255);

impl CollationId {
    /// `get_charset`
    pub fn get(self) -> Option<&'static Collation> {
        COLLATIONS
            .binary_search_by_key(&self.0, |c| c.id)
            .ok()
            .map(|i| &COLLATIONS[i])
    }
}

fn eq(name: &str, wanted: &[u8]) -> bool {
    name.as_bytes().eq_ignore_ascii_case(wanted)
}

/// `get_charset_by_csname(…, MY_CS_PRIMARY)`
pub fn get_charset_by_csname(name: &[u8]) -> Option<&'static Collation> {
    let name = if eq("utf8", name) { b"utf8mb3" } else { name };
    COLLATIONS.iter().find(|c| c.primary && eq(c.csname, name))
}

/// `get_charset_by_name`
pub fn get_charset_by_name(name: &[u8]) -> Option<&'static Collation> {
    let renamed = match name {
        [a, b, c, d, b'_', rest @ ..] if eq("utf8", &[*a, *b, *c, *d]) => Some([b"utf8mb3_", rest].concat()),
        _ => None,
    };
    COLLATIONS
        .iter()
        .find(|c| eq(c.name, renamed.as_deref().unwrap_or(name)))
}

/// `get_old_charset_by_name`: names from before MySQL 4.1.
pub fn get_old_charset_by_name(name: &[u8]) -> Option<&'static Collation> {
    const OLD_CONV: &[(&str, &str)] = &[
        ("cp1251_koi8", "cp1251"),
        ("cp1250_latin2", "cp1250"),
        ("kam_latin2", "keybcs2"),
        ("mac_latin2", "MacRoman"),
        ("macce_latin2", "MacCE"),
        ("pc2_latin2", "pclatin2"),
        ("vga_latin2", "pclatin1"),
        ("koi8_cp1251", "koi8r"),
        ("win1251ukr_koi8_ukr", "win1251ukr"),
        ("koi8_ukr_win1251ukr", "koi8u"),
    ];
    OLD_CONV
        .iter()
        .find(|c| eq(c.0, name))
        .and_then(|c| get_charset_by_csname(c.1.as_bytes()))
}

/// `is_deprecated`
pub fn is_deprecated(csname: &str) -> bool {
    matches!(csname, "ucs2" | "macroman" | "macce" | "dec8" | "hp8")
}
