// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4: share/messages_to_*.txt, sql/derror.cc, mysys/my_error.cc, strings/my_vsnprintf.cc.

//! MySQL's error numbers, SQLSTATEs and messages, and the `printf` its messages are written for.

mod ee;
mod ha_err;
mod printf;

pub use ee::*;
pub use ha_err::HaError;
pub use printf::{Arg, format};

#[allow(non_upper_case_globals)]
mod generated {
    use super::Message;
    include!(concat!(env!("OUT_DIR"), "/messages.rs"));
}
pub use generated::*;

/// Messages of the error log have numbers from here on.
pub const ER_SERVER_RANGE_START: u32 = 10_000;

/// One entry of the message files.
#[derive(Debug)]
pub struct Message {
    pub code: u32,
    pub name: &'static str,
    /// Empty when the file names none: `HY000` then.
    pub sqlstate: &'static str,
    pub odbc: &'static str,
    /// Short language name and text, English first.
    pub texts: &'static [(&'static str, &'static str)],
}

pub fn message(code: u32) -> Option<&'static Message> {
    MESSAGES
        .binary_search_by_key(&code, |m| m.code)
        .ok()
        .map(|i| &MESSAGES[i])
}

/// `mysql_errno_to_sqlstate`
pub fn sqlstate(code: u32) -> &'static str {
    match message(code) {
        Some(m) if !m.sqlstate.is_empty() => m.sqlstate,
        _ => "HY000",
    }
}

/// `ER_DEFAULT`: the English text, still with its `printf` directives.
pub fn text(code: u32) -> &'static str {
    text_in(code, "eng")
}

/// `ER_THD`: the text in a language of `LANGUAGES` (short name), else the English one.
pub fn text_in(code: u32, language: &str) -> &'static str {
    if (EE_ERROR_FIRST..=EE_ERROR_LAST).contains(&code) {
        return ee::GLOBERRS[(code - EE_ERROR_FIRST) as usize].1;
    }
    let Some(m) = message(code) else { return "Unknown error" };
    let find = |l: &str| m.texts.iter().find(|t| t.0 == l).map(|t| t.1);
    find(language).or_else(|| find("eng")).unwrap_or("")
}

/// `mysql_errno_to_symbol`
pub fn symbol(code: u32) -> Option<&'static str> {
    match ee::GLOBERRS.get((code.wrapping_sub(EE_ERROR_FIRST)) as usize) {
        Some(e) => Some(e.0),
        None => message(code).map(|m| m.name),
    }
}

/// `mysql_symbol_to_errno`
pub fn symbol_to_errno(name: &str) -> Option<u32> {
    let base = ee::GLOBERRS.iter().position(|e| e.0.eq_ignore_ascii_case(name));
    base.map(|i| i as u32 + EE_ERROR_FIRST).or_else(|| {
        MESSAGES
            .iter()
            .find(|m| m.name.eq_ignore_ascii_case(name))
            .map(|m| m.code)
    })
}

/// The whole message of an error: `error!(ER_NO_SUCH_TABLE, "test", "t1")`.
#[macro_export]
macro_rules! error {
    ($code:expr $(, $arg:expr)* $(,)?) => {
        $crate::format($crate::text($code), &[$($crate::Arg::from($arg)),*])
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_and_texts_are_mysqls() {
        assert_eq!(ER_NO, 1002);
        assert_eq!(ER_PARSE_ERROR, 1064);
        assert_eq!(ER_NOT_SUPPORTED_AUTH_MODE, 1251);
        assert_eq!(sqlstate(ER_NO_SUCH_TABLE), "42S02");
        assert_eq!(sqlstate(ER_NO), "HY000");
        assert_eq!(error!(ER_NO_SUCH_TABLE, "test", "t1"), b"Table 'test.t1' doesn't exist");
        assert_eq!(message(1000).unwrap().name, "OBSOLETE_ER_HASHCHK");
        assert_eq!(ER_SERVER_STARTUP_MSG, 10931);
        assert!(MESSAGES.windows(2).all(|w| w[0].code < w[1].code));
    }
}
