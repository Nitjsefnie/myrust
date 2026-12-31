// Copyright (c) 2000, 2026, Oracle and/or its affiliates.

//! What the parser reports: an error, or warnings beside a tree. Kept as numbers and arguments, so that the session
//! can put them into its own language.

use errors::Arg;

/// An argument of a message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ErrorArg {
    Int(i64),
    Uint(u64),
    Str(Box<[u8]>),
    /// The text of another message, `ER_THD(thd, code)`.
    Text(u32),
    /// Another message with its arguments.
    Message(Box<Message>),
}

impl From<&[u8]> for ErrorArg {
    fn from(s: &[u8]) -> Self {
        ErrorArg::Str(s.into())
    }
}
impl From<&str> for ErrorArg {
    fn from(s: &str) -> Self {
        ErrorArg::Str(s.as_bytes().into())
    }
}
impl From<&crate::LexString> for ErrorArg {
    fn from(s: &crate::LexString) -> Self {
        ErrorArg::Str(s.as_bytes().into())
    }
}
impl From<u64> for ErrorArg {
    fn from(n: u64) -> Self {
        ErrorArg::Uint(n)
    }
}
impl From<i64> for ErrorArg {
    fn from(n: i64) -> Self {
        ErrorArg::Int(n)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Message {
    pub code: u32,
    /// Whose text it has: `code`, but for a few warnings.
    pub text: u32,
    /// A text of its own, `my_printf_error(code, format)`.
    pub format: Option<&'static str>,
    pub args: Vec<ErrorArg>,
}

impl Message {
    pub fn new(code: u32, args: Vec<ErrorArg>) -> Message {
        Message {
            code,
            text: code,
            format: None,
            args,
        }
    }

    /// The whole message in a language of `errors::LANGUAGES`.
    pub fn text_in(&self, language: &str) -> Vec<u8> {
        let inner: Vec<Vec<u8>> = self
            .args
            .iter()
            .map(|arg| match arg {
                ErrorArg::Message(message) => message.text_in(language),
                _ => Vec::new(),
            })
            .collect();
        let args: Vec<Arg> = self
            .args
            .iter()
            .zip(&inner)
            .map(|(arg, inner)| match arg {
                ErrorArg::Message(_) => Arg::Str(inner),
                ErrorArg::Int(n) => Arg::Int(*n),
                ErrorArg::Uint(n) => Arg::Uint(*n),
                ErrorArg::Str(s) => Arg::Str(s),
                ErrorArg::Text(code) => Arg::Str(errors::text_in(*code, language).as_bytes()),
            })
            .collect();
        let format = self.format.unwrap_or_else(|| errors::text_in(self.text, language));
        errors::format(format, &args)
    }

    pub fn to_text(&self) -> Vec<u8> {
        self.text_in("eng")
    }
}

/// `Sql_condition::enum_severity_level`, of a statement that goes on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Level {
    Note,
    Warning,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Warning {
    pub level: Level,
    pub message: Message,
}

/// Why a statement was refused.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParseError {
    pub message: Message,
    /// What was reported before the error.
    pub warnings: Vec<Warning>,
}

/// An error on its way out of the actions.
pub type Reported = Box<Message>;

/// `my_error(code, ...)`, as a value to return.
pub fn my_error(code: u32, args: Vec<ErrorArg>) -> Reported {
    Box::new(Message::new(code, args))
}

/// `error!(ER_X, arg, ...)`: the `Reported` of an error.
#[macro_export]
macro_rules! reported {
    ($code:expr $(, $arg:expr)* $(,)?) => {
        $crate::error::my_error($code, vec![$($crate::error::ErrorArg::from($arg)),*])
    };
}
