// Copyright (c) 2005, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/sql_locale.cc.

pub use crate::locale_tables::MY_LOCALES;

/// `MY_LOCALE`, as far as the variables need it: the names of months and days are not here yet.
#[derive(Debug)]
pub struct Locale {
    pub number: u16,
    pub name: &'static str,
    /// The language of its error messages, by the long name of `errors::LANGUAGES`.
    pub errmsgs: &'static str,
}

/// `my_locale_by_number`
pub fn my_locale_by_number(number: u64) -> Option<&'static Locale> {
    MY_LOCALES.iter().find(|l| u64::from(l.number) == number)
}

/// `my_locale_by_name`: a locale, or the name of a language that a directory of messages is named after.
pub fn my_locale_by_name(name: &[u8]) -> Option<&'static Locale> {
    MY_LOCALES.iter().find(|l| l.name.as_bytes().eq_ignore_ascii_case(name))
}

impl Locale {
    /// The short name of the language of its messages, for `Thd::message_language`.
    pub fn language(&self) -> &'static str {
        errors::LANGUAGES
            .iter()
            .find(|l| l.0 == self.errmsgs)
            .map_or("eng", |l| l.1)
    }
}
