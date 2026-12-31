// Copyright (c) 2002, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/sp_head.h (sp_name), sql/sp.cc (sp_check_name).

//! `SpName`: the name of a stored program.

use crate::error::Reported;
use crate::lex_string::LexString;
use crate::parse_tree_helpers::{c_str, is_longer_than};
use crate::reported;
use crate::sql_parse::Parser;
use errors::*;

const NAME_CHAR_LEN: usize = 64;

/// `sp_name`
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SpName {
    /// `None`: the current database, `LEX::copy_db_to`; `m_explicit_name` says that there is one.
    pub db: Option<LexString>,
    pub name: LexString,
}

/// `sp_check_name`
pub(crate) fn sp_check_name(name: &[u8]) -> Result<(), Reported> {
    if name.first().is_none_or(|&c| c == 0) || name.last() == Some(&b' ') {
        return Err(reported!(ER_SP_WRONG_NAME, c_str(name)));
    }
    match is_longer_than(name, NAME_CHAR_LEN) {
        true => Err(reported!(ER_TOO_LONG_IDENT, c_str(name))),
        false => Ok(()),
    }
}

impl Parser<'_> {
    /// `sp_name: ident '.' ident | ident`
    pub(crate) fn sp_name(&self, db: Option<LexString>, name: LexString) -> Result<Box<SpName>, Reported> {
        let db = db.map(|db| self.check_and_convert_db_name(db)).transpose()?;
        sp_check_name(&name)?;
        Ok(Box::new(SpName { db, name }))
    }
}
