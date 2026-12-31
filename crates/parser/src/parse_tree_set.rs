// Copyright (c) 2013, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/parse_tree_nodes.h: SET.

//! `SET`. MySQL has a class for each place of a value in the list; what they keep apart is here in `type_` of a value.

use crate::error::Reported;
use crate::lex_string::LexString;
use crate::lex_user::LexUser;
use crate::parse_location::Pos;
use crate::parse_tree_items::{Expr, VarType};
use crate::reported;
use crate::sql_parse::Parser;
use errors::*;
use strings::CharsetInfo;

/// `PT_set`. In a stored program every value is an instruction of its own, whose text begins at the end of `set_pos` or of
/// the value's `delimiter_pos`.
#[derive(Clone, Debug)]
pub struct PtSet {
    pub pos: Pos,
    pub set_pos: Pos,
    pub list: PtStartOptionValueList,
}

/// `PT_start_option_value_list`
#[derive(Clone, Debug)]
pub enum PtStartOptionValueList {
    /// `PT_start_option_value_list_no_type`, `PT_start_option_value_list_type`, `PT_option_value_list`: from left to right.
    Values(Vec<PtOptionValue>),
    /// `PT_start_option_value_list_transaction`, `..._following_option_type_transaction`: `SET [GLOBAL] TRANSACTION ...`
    Transaction {
        type_: VarType,
        characteristics: PtTransactionCharacteristics,
    },
    Password(Box<PtSetPassword>),
}

/// An element of the list: `PT_option_value_type`, or `PT_option_value_no_option_type` without a type.
#[derive(Clone, Debug)]
pub struct PtOptionValue {
    /// `value_pos`, `head_pos`
    pub pos: Pos,
    /// Where the comma before it stands; for the first one, `SET`.
    pub delimiter_pos: Pos,
    /// `GLOBAL a = 1`. A value without a type has that of the last one before it which has one, `SESSION` at first.
    pub type_: Option<VarType>,
    pub value: OptionValueKind,
}

/// `PT_option_value_no_option_type` and `PT_set_scoped_system_variable`. An `expr` of `None` is `DEFAULT`.
#[derive(Clone, Debug)]
pub enum OptionValueKind {
    /// `PT_set_scoped_system_variable`: after a type.
    ScopedSystemVariable {
        varpos: Pos,
        opt_prefix: Option<LexString>,
        name: LexString,
        opt_expr: Option<Expr>,
    },
    /// `PT_set_variable`: a variable of the stored program, `NEW.x` in a trigger, or a system variable.
    Variable {
        varpos: Pos,
        opt_prefix: Option<LexString>,
        name: LexString,
        expr_pos: Pos,
        opt_expr: Option<Expr>,
    },
    /// `PT_option_value_no_option_type_user_var`: `@a = 1`
    UserVar { name: LexString, expr: Expr },
    /// `PT_set_system_variable`: `@@global.a = 1`
    SystemVariable {
        scope: VarType,
        name_pos: Pos,
        opt_prefix: Option<LexString>,
        name: LexString,
        opt_expr: Option<Expr>,
    },
    /// `PT_option_value_no_option_type_charset`: `CHARACTER SET x`, `None` for `DEFAULT`.
    Charset { opt_charset: Option<&'static CharsetInfo> },
    /// `PT_set_names`, without a character set for `DEFAULT`.
    Names {
        opt_charset: Option<&'static CharsetInfo>,
        opt_collation: Option<&'static CharsetInfo>,
    },
    /// `PT_option_value_no_option_type_names`: `NAMES = x`, an error.
    WrongNames { error_pos: Pos },
}

/// `enum_tx_isolation`
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum TxIsolation {
    ReadUncommitted,
    ReadCommitted,
    RepeatableRead,
    Serializable,
}

/// `PT_transaction_characteristics`: they set `transaction_read_only` and `transaction_isolation`.
#[derive(Clone, Copy, Debug, Default)]
pub struct PtTransactionCharacteristics {
    pub pos: Pos,
    pub read_only: Option<bool>,
    pub isolation: Option<TxIsolation>,
}

/// `PT_option_value_no_option_type_password`, `PT_option_value_no_option_type_password_for`
#[derive(Clone, Debug)]
pub struct PtSetPassword {
    pub pos: Pos,
    /// `None`: `SET PASSWORD = ...`, for the account that the session uses.
    pub user: Option<Box<LexUser>>,
    /// `None`: `TO RANDOM`.
    pub password: Option<LexString>,
    pub current_password: Option<LexString>,
    pub retain_current_password: bool,
    /// The text of the statement ends here in a stored program.
    pub expr_pos: Pos,
}

impl Parser<'_> {
    /// What `do_contextualize` of the values refuses without a look at the system variables.
    pub(crate) fn check_set(&mut self, set: &PtSet) -> Result<(), Reported> {
        match &set.list {
            PtStartOptionValueList::Values(list) => {
                list.iter().try_for_each(|value| self.check_option_value(&value.value))
            }
            PtStartOptionValueList::Transaction { type_, .. } => match type_ {
                VarType::Persist | VarType::PersistOnly => Err(reported!(ER_CANNOT_PERSIST_TRANSACTION_ISOLATION)),
                _ => Ok(()),
            },
            PtStartOptionValueList::Password(password) => {
                self.contains_plaintext_password = true;
                match password.user.is_none() && self.find_sp_variable(b"password").is_some() {
                    true => Err(reported!(ER_SP_BAD_VAR_SHADOW, "password")),
                    false => Ok(()),
                }
            }
        }
    }

    fn check_option_value(&mut self, value: &OptionValueKind) -> Result<(), Reported> {
        match value {
            OptionValueKind::ScopedSystemVariable {
                varpos,
                opt_prefix,
                name,
                ..
            } => match opt_prefix {
                Some(prefix) if self.is_transition_variable_prefix(prefix) => Err(self.syntax_error_at(*varpos)),
                None if self.find_sp_variable(name).is_some() => Err(self.syntax_error_at(*varpos)),
                _ => Ok(()),
            },
            OptionValueKind::Variable {
                opt_prefix,
                name,
                expr_pos,
                opt_expr,
                ..
            } => match opt_prefix {
                Some(prefix) if self.is_transition_variable_prefix(prefix) => {
                    self.check_transition_variable(prefix, *expr_pos, opt_expr.is_some())
                }
                None if opt_expr.is_none() && self.find_sp_variable(name).is_some() => {
                    Err(self.syntax_error_at(*expr_pos))
                }
                _ => Ok(()),
            },
            OptionValueKind::SystemVariable {
                name_pos,
                opt_prefix: Some(prefix),
                ..
            } if self.is_transition_variable_prefix(prefix) => Err(self.syntax_error_at(*name_pos)),
            OptionValueKind::Names {
                opt_charset: Some(cs),
                opt_collation: Some(collation),
            } if cs.csname != collation.csname => Err(reported!(
                ER_COLLATION_CHARSET_MISMATCH,
                collation.m_coll_name,
                cs.csname
            )),
            OptionValueKind::WrongNames { error_pos } => match self.find_sp_variable(b"names").is_some() {
                true => Err(reported!(ER_SP_BAD_VAR_SHADOW, "names")),
                false => Err(self.syntax_error_at(*error_pos)),
            },
            _ => Ok(()),
        }
    }
}
