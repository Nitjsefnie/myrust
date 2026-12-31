// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/table.h (LEX_USER and its parts), sql/table.cc, sql/sql_parse.cc (check_host_name).

//! `LexUser`: an account or a role as a statement names it, with what it says about it.

use crate::error::{Message, Reported};
use crate::lex_string::LexString;
use crate::parse_tree_helpers::{check_string_byte_length, check_string_char_length};
use crate::sql_mode::MODE_NO_BACKSLASH_ESCAPES;
use crate::sql_parse::Parser;
use errors::*;
use strings::my_charset_utf8mb3_general_ci;

const USERNAME_CHAR_LENGTH: usize = 32;
const HOSTNAME_LENGTH: usize = 255;

/// `LEX_USER`
#[derive(Clone, Debug, Default)]
pub struct LexUser {
    /// `None` with a `host` of `None`: `CURRENT_USER`, or `USER()`.
    pub user: Option<LexString>,
    /// In lower case; `%` where none is given.
    pub host: Option<LexString>,
    /// `REPLACE 'password'`; `uses_replace_clause` says that it is there.
    pub current_auth: Option<LexString>,
    pub retain_current_password: bool,
    pub discard_old_password: bool,
    pub first_factor_auth_info: LexMfa,
    pub mfa_list: Vec<LexMfa>,
    pub with_initial_auth: bool,
}

/// `LEX_MFA`: one way in which an account authenticates.
#[derive(Clone, Debug)]
pub struct LexMfa {
    pub plugin: LexString,
    pub auth: Option<LexString>,
    pub challenge_response: Option<LexString>,
    pub nth_factor: u32,
    /// `IDENTIFIED BY`: `auth` is a password.
    pub uses_identified_by_clause: bool,
    /// `IDENTIFIED WITH plugin AS`: `auth` is a hash.
    pub uses_authentication_string_clause: bool,
    pub uses_identified_with_clause: bool,
    /// `RANDOM PASSWORD`
    pub has_password_generator: bool,
    /// `INITIAL AUTHENTICATION`
    pub passwordless: bool,
    pub add_factor: bool,
    pub modify_factor: bool,
    pub drop_factor: bool,
    pub requires_registration: bool,
    pub unregister: bool,
    pub init_registration: bool,
    pub finish_registration: bool,
}

impl Default for LexMfa {
    fn default() -> Self {
        LexMfa {
            plugin: LexString::default(),
            auth: None,
            challenge_response: None,
            nth_factor: 1,
            uses_identified_by_clause: false,
            uses_authentication_string_clause: false,
            uses_identified_with_clause: false,
            has_password_generator: false,
            passwordless: false,
            add_factor: false,
            modify_factor: false,
            drop_factor: false,
            requires_registration: false,
            unregister: false,
            init_registration: false,
            finish_registration: false,
        }
    }
}

impl LexUser {
    /// `uses_replace_clause`
    pub fn uses_replace_clause(&self) -> bool {
        self.current_auth.is_some()
    }

    /// It stands for the account of the session.
    pub fn is_current_user(&self) -> bool {
        self.user.is_none()
    }
}

/// `trim_whitespace`: the space of `utf8mb3`, which has the vertical tab besides that of Rust.
pub(crate) fn trim_whitespace(s: &[u8]) -> &[u8] {
    let space = |c: &u8| matches!(c, b' ' | b'\t'..=b'\r');
    let start = s.iter().position(|c| !space(c)).unwrap_or(s.len());
    let end = s.iter().rposition(|c| !space(c)).map_or(start, |last| last + 1);
    &s[start..end]
}

impl Parser<'_> {
    /// `LEX_USER::alloc(thd, user, host)`
    pub(crate) fn lex_user(&mut self, user: LexString, host: Option<LexString>) -> Result<Box<LexUser>, Reported> {
        // Space at the ends would be lost in the `CHAR` columns that keep the names.
        let name = LexString::new(trim_whitespace(&user));
        let host_name = host.as_ref().map(|host| LexString::new(trim_whitespace(host)));
        let trimmed = |a: &LexString, b: &LexString| a.len() > b.len();
        if trimmed(&user, &name) || host.iter().zip(&host_name).any(|(a, b)| trimmed(a, b)) {
            self.warn_user_trimmed(&name, host_name.as_deref().unwrap_or(b"%"));
        }
        check_string_char_length(&name, ER_USERNAME, USERNAME_CHAR_LENGTH)?;
        let host = match host_name {
            None => "%".into(),
            Some(host) => {
                check_host_name(&host)?;
                let mut host = host.to_vec();
                my_charset_utf8mb3_general_ci.casedn(&mut host);
                host.into()
            }
        };
        Ok(Box::new(LexUser {
            user: Some(name),
            host: Some(host),
            ..Default::default()
        }))
    }

    fn warn_user_trimmed(&mut self, user: &[u8], host: &[u8]) {
        let mut account = Vec::new();
        self.append_query_string(user, &mut account);
        account.push(b'@');
        self.append_query_string(host, &mut account);
        self.lip
            .push_warning(Message::new(ER_WARN_ACCOUNT_TRIMMED, vec![account[..].into()]));
    }

    /// `append_query_string`, for a string in `utf8mb3`.
    fn append_query_string(&self, from: &[u8], to: &mut Vec<u8>) {
        to.push(b'\'');
        let backslash = self.lip.sql_mode() & MODE_NO_BACKSLASH_ESCAPES == 0;
        for &c in from {
            match c {
                b'\'' if !backslash => to.push(c),
                b'\\' | b'\'' | b'"' | 0 | b'\n' | b'\r' | 0x1a if backslash => to.push(b'\\'),
                _ => {}
            }
            to.push(match c {
                0 if backslash => b'0',
                b'\n' if backslash => b'n',
                b'\r' if backslash => b'r',
                0x1a if backslash => b'Z',
                _ => c,
            });
        }
        to.push(b'\'');
    }
}

/// `check_host_name`
pub(crate) fn check_host_name(host: &[u8]) -> Result<(), Reported> {
    check_string_byte_length(host, ER_HOSTNAME, HOSTNAME_LENGTH)?;
    match host.contains(&b'@') {
        true => {
            let mut message = Message::new(ER_UNKNOWN_ERROR, vec![]);
            message.format = Some("Malformed hostname (illegal symbol: '@')");
            Err(Box::new(message))
        }
        false => Ok(()),
    }
}
