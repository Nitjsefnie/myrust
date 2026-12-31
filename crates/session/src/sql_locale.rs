// Copyright (c) 2005, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/sql_locale.cc.

pub use crate::locale_tables::MY_LOCALES;

/// `MY_LOCALE`
#[derive(Debug)]
pub struct Locale {
    pub number: u16,
    pub name: &'static str,
    /// The language of its error messages, by the long name of `errors::LANGUAGES`.
    pub errmsgs: &'static str,
    /// The names, from January and from Monday on.
    pub month_names: &'static [&'static str; 12],
    pub ab_month_names: &'static [&'static str; 12],
    pub day_names: &'static [&'static str; 7],
    pub ab_day_names: &'static [&'static str; 7],
    /// In characters.
    pub max_month_name_length: u32,
    pub max_day_name_length: u32,
    pub decimal_point: u8,
    /// 0: none.
    pub thousand_sep: u8,
    /// How many digits stand together, from the right; the last number holds for the rest.
    pub grouping: &'static [u8],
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
