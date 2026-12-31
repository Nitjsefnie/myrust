// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4: sql/auth/auth_acls.h, sql/parse_tree_helpers.cc (apply_privileges), sql/parse_tree_nodes.h (roles,
// privileges), and what sql/sql_yacc.yy writes into `LEX` for accounts.

//! `CREATE USER`, `ALTER USER`, `GRANT`, `REVOKE`.

use crate::error::{Message, Reported};
use crate::lex_string::LexString;
use crate::lex_user::{LexMfa, LexUser};
use crate::parse_location::Pos;
use crate::parse_tree_helpers::c_str;
use crate::parse_tree_nodes::TableIdent;
use crate::reported;
use crate::sql_parse::Parser;
use crate::statement::RoleEnum;
use errors::*;
use strings::my_charset_utf8mb3_general_ci;

pub const SELECT_ACL: u32 = 1 << 0;
pub const INSERT_ACL: u32 = 1 << 1;
pub const UPDATE_ACL: u32 = 1 << 2;
pub const DELETE_ACL: u32 = 1 << 3;
pub const CREATE_ACL: u32 = 1 << 4;
pub const DROP_ACL: u32 = 1 << 5;
pub const RELOAD_ACL: u32 = 1 << 6;
pub const SHUTDOWN_ACL: u32 = 1 << 7;
pub const PROCESS_ACL: u32 = 1 << 8;
pub const FILE_ACL: u32 = 1 << 9;
pub const GRANT_ACL: u32 = 1 << 10;
pub const REFERENCES_ACL: u32 = 1 << 11;
pub const INDEX_ACL: u32 = 1 << 12;
pub const ALTER_ACL: u32 = 1 << 13;
pub const SHOW_DB_ACL: u32 = 1 << 14;
pub const SUPER_ACL: u32 = 1 << 15;
pub const CREATE_TMP_ACL: u32 = 1 << 16;
pub const LOCK_TABLES_ACL: u32 = 1 << 17;
pub const EXECUTE_ACL: u32 = 1 << 18;
pub const REPL_SLAVE_ACL: u32 = 1 << 19;
pub const REPL_CLIENT_ACL: u32 = 1 << 20;
pub const CREATE_VIEW_ACL: u32 = 1 << 21;
pub const SHOW_VIEW_ACL: u32 = 1 << 22;
pub const CREATE_PROC_ACL: u32 = 1 << 23;
pub const ALTER_PROC_ACL: u32 = 1 << 24;
pub const CREATE_USER_ACL: u32 = 1 << 25;
pub const EVENT_ACL: u32 = 1 << 26;
pub const TRIGGER_ACL: u32 = 1 << 27;
pub const CREATE_TABLESPACE_ACL: u32 = 1 << 28;
pub const CREATE_ROLE_ACL: u32 = 1 << 29;
pub const DROP_ROLE_ACL: u32 = 1 << 30;

/// `PT_role_or_privilege`: which of the two it is shows only behind the list.
#[derive(Clone, Debug)]
pub struct PtRoleOrPrivilege {
    pub errpos: Pos,
    pub kind: RoleOrPrivilege,
}

#[derive(Clone, Debug)]
pub enum RoleOrPrivilege {
    RoleAtHost {
        role: LexString,
        host: LexString,
    },
    RoleOrDynamicPrivilege(LexString),
    /// `PT_dynamic_privilege`: with columns, which MySQL drops.
    DynamicPrivilege(LexString),
    StaticPrivilege {
        grant: u32,
        columns: Vec<LexString>,
    },
}

/// What `apply_privileges` puts into `LEX`.
#[derive(Clone, Debug, Default)]
pub struct Privileges {
    /// `ALL [PRIVILEGES]`: `GLOBAL_ACLS`, or what the kind of the object leaves of it; the rest is empty then.
    pub all_privileges: bool,
    /// `LEX::grant`: privileges on the whole object. `WITH GRANT OPTION` adds `GRANT_ACL`.
    pub grant: u32,
    /// `LEX::columns`: columns with their privileges.
    pub columns: Vec<(LexString, u32)>,
    /// `LEX::grant_tot_col`: all privileges of columns together.
    pub grant_tot_col: u32,
    /// In capital letters.
    pub dynamic_privileges: Vec<LexString>,
    /// `LEX::grant_privilege`: `GRANT OPTION` is in the list.
    pub grant_privilege: bool,
}

/// `Acl_type`, and the proxies.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AclType {
    Table,
    Function,
    Procedure,
    Library,
}

/// `grant_ident`
#[derive(Clone, Debug)]
pub enum GrantIdent {
    /// `*`: the current database.
    CurrentDb,
    /// `db.*`
    Db(LexString),
    /// `*.*`
    Global,
    /// `db.t` or `t`: a table or a stored program.
    Table(TableIdent),
}

/// `LEX_GRANT_AS`: `AS user WITH ROLE ...`
#[derive(Clone, Debug)]
pub struct GrantAs {
    pub user: LexUser,
    pub role_type: RoleEnum,
    /// The roles of `ROLE_NAME`; for `ROLE_ALL` those after `EXCEPT`.
    pub role_list: Vec<LexUser>,
}

/// `opt_with_roles`
pub(crate) type WithRoles = (RoleEnum, Vec<LexUser>);

/// `GRANT` or `REVOKE` of privileges.
#[derive(Clone, Debug)]
pub struct GrantPrivileges {
    pub privileges: Privileges,
    pub acl_type: AclType,
    pub ident: GrantIdent,
    pub users: Vec<LexUser>,
}

/// `REVOKE [IF EXISTS] ... [IGNORE UNKNOWN USER]`
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RevokeOptions {
    pub if_exists: bool,
    pub ignore_unknown_user: bool,
}

/// The statements `GRANT` and `REVOKE`.
#[derive(Clone, Debug)]
pub enum GrantStatement {
    /// `PT_grant_roles`
    GrantRoles {
        roles: Vec<LexUser>,
        users: Vec<LexUser>,
        with_admin_option: bool,
    },
    Grant {
        grant: Box<GrantPrivileges>,
        grant_as: Option<Box<GrantAs>>,
    },
    GrantProxy {
        /// Whose rights the others get.
        proxied: Box<LexUser>,
        users: Vec<LexUser>,
        with_grant_option: bool,
    },
    /// `PT_revoke_roles`
    RevokeRoles {
        roles: Vec<LexUser>,
        users: Vec<LexUser>,
        options: RevokeOptions,
    },
    Revoke {
        grant: Box<GrantPrivileges>,
        options: RevokeOptions,
    },
    /// `REVOKE ALL PRIVILEGES, GRANT OPTION FROM ...`
    RevokeAll {
        users: Vec<LexUser>,
        options: RevokeOptions,
    },
    RevokeProxy {
        proxied: Box<LexUser>,
        users: Vec<LexUser>,
        options: RevokeOptions,
    },
}

/// `SSL_type`
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SslType {
    #[default]
    NotSpecified,
    None,
    Any,
    X509,
    Specified,
}

/// `REQUIRE`: `LEX::ssl_type`, `x509_subject`, `x509_issuer`, `ssl_cipher`.
#[derive(Clone, Debug, Default)]
pub struct RequireClause {
    pub ssl_type: SslType,
    pub x509_subject: Option<LexString>,
    pub x509_issuer: Option<LexString>,
    pub ssl_cipher: Option<LexString>,
}

/// One element of `REQUIRE`.
pub enum RequireElement {
    Subject(LexString),
    Issuer(LexString),
    Cipher(LexString),
}

impl RequireClause {
    pub(crate) fn add(&mut self, element: RequireElement) -> Result<(), Reported> {
        let (mine, value, name) = match element {
            RequireElement::Subject(s) => (&mut self.x509_subject, s, "SUBJECT"),
            RequireElement::Issuer(s) => (&mut self.x509_issuer, s, "ISSUER"),
            RequireElement::Cipher(s) => (&mut self.ssl_cipher, s, "CIPHER"),
        };
        if mine.is_some() {
            return Err(reported!(ER_DUP_ARGUMENT, name));
        }
        *mine = Some(value);
        self.ssl_type = SslType::Specified;
        Ok(())
    }
}

/// `USER_RESOURCES`: `None` is not given.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct UserResources {
    pub questions: Option<u32>,
    pub updates: Option<u32>,
    pub conn_per_hour: Option<u32>,
    pub user_conn: Option<u32>,
}

impl UserResources {
    pub(crate) fn merge(&mut self, next: UserResources) {
        self.questions = next.questions.or(self.questions);
        self.updates = next.updates.or(self.updates);
        self.conn_per_hour = next.conn_per_hour.or(self.conn_per_hour);
        self.user_conn = next.user_conn.or(self.user_conn);
    }
}

/// `PASSWORD EXPIRE`
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PasswordExpire {
    /// At once.
    Now,
    Interval(u16),
    Never,
    Default,
}

/// A number, or `DEFAULT`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OrDefault<T> {
    Default,
    Value(T),
}

/// `Lex_acl_attrib_udyn`
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RequireCurrent {
    Default,
    Yes,
    No,
}

/// `LEX_ALTER`: what a statement says about passwords and locks. `None` is not given: MySQL's `update_...` is off.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LexAlter {
    pub account_locked: Option<bool>,
    pub password_expire: Option<PasswordExpire>,
    pub password_history_length: Option<OrDefault<u32>>,
    /// In days.
    pub password_reuse_interval: Option<OrDefault<u32>>,
    pub update_password_require_current: Option<RequireCurrent>,
    pub failed_login_attempts: Option<u32>,
    /// -1: `UNBOUNDED`
    pub password_lock_time: Option<i32>,
}

impl LexAlter {
    pub(crate) fn merge(&mut self, next: LexAlter) {
        macro_rules! merge {
            ($($field:ident)*) => { $(self.$field = next.$field.or(self.$field);)* };
        }
        merge!(account_locked password_expire password_history_length password_reuse_interval);
        merge!(update_password_require_current failed_login_attempts password_lock_time);
    }
}

/// `enum_alter_user_attribute`, `LEX::alter_user_comment_text`
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum UserAttribute {
    #[default]
    None,
    Attribute(LexString),
    Comment(LexString),
}

/// `CREATE USER`, `ALTER USER`
#[derive(Clone, Debug, Default)]
pub struct UserStatement {
    /// `IF NOT EXISTS`, `IF EXISTS`
    pub if_exists: bool,
    pub users: Vec<LexUser>,
    /// Of `CREATE USER` only.
    pub default_roles: Vec<LexUser>,
    pub require: RequireClause,
    pub mqh: UserResources,
    pub alter_password: LexAlter,
    pub attribute: UserAttribute,
}

impl LexUser {
    /// The password of `ALTER USER`.
    pub(crate) fn with_password(
        mut self: Box<Self>,
        auth: LexMfa,
        current_auth: Option<LexString>,
        retain_current_password: bool,
    ) -> Box<LexUser> {
        self.first_factor_auth_info = auth;
        self.current_auth = current_auth;
        self.retain_current_password = retain_current_password;
        self
    }

    /// `add_mfa_identifications`
    pub(crate) fn with_factors(mut self: Box<Self>, factors: Vec<LexMfa>) -> Box<LexUser> {
        self.mfa_list.extend(factors);
        self
    }
}

impl Parser<'_> {
    /// `PT_role_or_privilege::get_user`
    pub(crate) fn roles_of(&mut self, list: Vec<PtRoleOrPrivilege>) -> Result<Vec<LexUser>, Reported> {
        let mut roles = Vec::with_capacity(list.len());
        for role in list {
            roles.push(match role.kind {
                RoleOrPrivilege::RoleAtHost { role, host } => *self.lex_user(role, Some(host))?,
                RoleOrPrivilege::RoleOrDynamicPrivilege(role) => *self.lex_user(role, None)?,
                _ => return Err(self.syntax_error_text(role.errpos, "Illegal authorization identifier")),
            });
        }
        Ok(roles)
    }

    /// `apply_privileges`
    pub(crate) fn apply_privileges(&self, list: Vec<PtRoleOrPrivilege>) -> Result<Privileges, Reported> {
        let cs = my_charset_utf8mb3_general_ci;
        let mut privileges = Privileges::default();
        for privilege in list {
            match privilege.kind {
                RoleOrPrivilege::RoleAtHost { .. } => {
                    return Err(self.syntax_error_text(privilege.errpos, "Illegal privilege identifier"));
                }
                RoleOrPrivilege::RoleOrDynamicPrivilege(name) | RoleOrPrivilege::DynamicPrivilege(name) => {
                    privileges.dynamic_privileges.push(name.to_ascii_uppercase().into());
                }
                RoleOrPrivilege::StaticPrivilege { grant, columns } if columns.is_empty() => {
                    privileges.grant |= grant;
                    privileges.grant_privilege |= grant == GRANT_ACL;
                }
                RoleOrPrivilege::StaticPrivilege { grant, columns } => {
                    privileges.grant_tot_col |= grant;
                    for column in columns {
                        let same = |known: &&mut (LexString, u32)| cs.strcasecmp(c_str(&known.0), c_str(&column)) == 0;
                        match privileges.columns.iter_mut().find(same) {
                            Some(known) => known.1 |= grant,
                            None => privileges.columns.push((column, grant)),
                        }
                    }
                }
            }
        }
        Ok(privileges)
    }

    /// `GRANT` and `REVOKE` of privileges: columns are only those of a table.
    pub(crate) fn grant_privileges(
        &self,
        privileges: Privileges,
        acl_type: AclType,
        ident: GrantIdent,
        users: Vec<LexUser>,
    ) -> Result<Box<GrantPrivileges>, Reported> {
        if acl_type != AclType::Table && !privileges.columns.is_empty() {
            return Err(self.syntax_error());
        }
        Ok(Box::new(GrantPrivileges {
            privileges,
            acl_type,
            ident,
            users,
        }))
    }

    /// `SUPER` in the list of a `GRANT`.
    pub(crate) fn deprecated_super(&mut self) {
        let mut message = Message::new(ER_WARN_DEPRECATED_SYNTAX, vec![]);
        message.format = Some("The SUPER privilege identifier is deprecated");
        self.lip.push_warning(message);
    }
}
