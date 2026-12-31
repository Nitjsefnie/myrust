// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/parse_tree_nodes.h, sql/sql_tablespace.h, sql/sql_servers.h, sql/parse_tree_handler.h: the statements about things of the
// whole server.

//! Tablespaces, servers, reference systems, resource groups, plugins, components, `HANDLER`, `ALTER INSTANCE`, `CLONE`.

use crate::lex_string::LexString;
use crate::lex_user::LexUser;
use crate::parse_tree_accounts::SslType;
use crate::parse_tree_items::{Args, Expr, VarType};
use crate::parse_tree_nodes::{PtLimitClause, TableIdent};

/// `PT_alter_tablespace_option_base` and the classes made from it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TablespaceOption {
    InitialSize(u64),
    AutoextendSize(u64),
    MaxSize(u64),
    ExtentSize(u64),
    UndoBufferSize(u64),
    RedoBufferSize(u64),
    Nodegroup(u64),
    Comment(LexString),
    Engine(LexString),
    FileBlockSize(u64),
    /// `WAIT`, `NO_WAIT`
    WaitUntilCompleted(bool),
    Encryption(LexString),
    EngineAttribute(LexString),
}

/// The statements about tablespaces and logfile groups, by their `Sql_cmd_*`.
#[derive(Clone, Debug)]
pub enum TablespaceStatement {
    Create {
        name: LexString,
        datafile: Option<LexString>,
        logfile_group: Option<LexString>,
        options: Vec<TablespaceOption>,
    },
    AlterAddDatafile {
        name: LexString,
        datafile: LexString,
        options: Vec<TablespaceOption>,
    },
    AlterDropDatafile {
        name: LexString,
        datafile: LexString,
        options: Vec<TablespaceOption>,
    },
    AlterRename {
        name: LexString,
        new_name: LexString,
    },
    Alter {
        name: LexString,
        options: Vec<TablespaceOption>,
    },
    Drop {
        name: LexString,
        options: Vec<TablespaceOption>,
    },
    CreateUndo {
        name: LexString,
        datafile: LexString,
        options: Vec<TablespaceOption>,
    },
    AlterUndo {
        name: LexString,
        /// `SET ACTIVE`, `SET INACTIVE`
        active: bool,
        options: Vec<TablespaceOption>,
    },
    DropUndo {
        name: LexString,
        options: Vec<TablespaceOption>,
    },
    CreateLogfileGroup {
        name: LexString,
        undofile: LexString,
        options: Vec<TablespaceOption>,
    },
    AlterLogfileGroup {
        name: LexString,
        undofile: LexString,
        options: Vec<TablespaceOption>,
    },
    DropLogfileGroup {
        name: LexString,
        options: Vec<TablespaceOption>,
    },
}

/// `Server_options`
#[derive(Clone, Debug, Default)]
pub struct ServerOptions {
    pub server_name: LexString,
    /// `FOREIGN DATA WRAPPER`, of `CREATE SERVER` only.
    pub scheme: Option<LexString>,
    pub username: Option<LexString>,
    pub host: Option<LexString>,
    pub db: Option<LexString>,
    pub owner: Option<LexString>,
    pub password: Option<LexString>,
    pub socket: Option<LexString>,
    pub port: Option<u64>,
}

/// `Sql_cmd_srs_attributes`. MySQL checks the texts in `PT_create_srs::make_cmd()`.
#[derive(Clone, Debug, Default)]
pub struct SrsAttributes {
    pub srs_name: Option<LexString>,
    pub definition: Option<LexString>,
    pub organization: Option<LexString>,
    pub organization_coordsys_id: u64,
    pub description: Option<LexString>,
}

/// `PT_create_srs`
#[derive(Clone, Debug)]
pub struct CreateSrs {
    pub srid: u64,
    pub attributes: SrsAttributes,
    pub or_replace: bool,
    pub if_not_exists: bool,
}

/// `PT_create_resource_group`, `PT_alter_resource_group`; `None` is not given.
#[derive(Clone, Debug)]
pub struct ResourceGroup {
    pub name: LexString,
    /// First and last CPU of each range.
    pub cpu_list: Vec<(u32, u32)>,
    pub priority: Option<i32>,
    pub enabled: Option<bool>,
}

/// `alter_instance_action_enum`, with the channel of TLS.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AlterInstance {
    RotateInnodbMasterKey,
    RotateBinlogMasterKey,
    ReloadTls {
        /// `mysql_main` if none is given.
        channel_name: LexString,
        rollback_on_error: bool,
    },
    EnableInnodbRedo,
    DisableInnodbRedo,
    ReloadKeyring,
}

/// `enum_ha_read_modes`
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HaReadMode {
    First,
    Next,
    Prev,
    Last,
}

/// `ha_rkey_function`, those of `HANDLER`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HaRkeyFunction {
    ReadKeyExact,
    ReadKeyOrNext,
    ReadKeyOrPrev,
    ReadAfterKey,
    ReadBeforeKey,
}

/// `PT_handler_*`
#[derive(Clone, Debug)]
pub enum HandlerStatement {
    Open {
        table: Box<TableIdent>,
        opt_table_alias: Option<LexString>,
    },
    Close {
        name: LexString,
    },
    TableScan {
        name: LexString,
        mode: HaReadMode,
        opt_where_clause: Option<Expr>,
        opt_limit_clause: Option<Box<PtLimitClause>>,
    },
    IndexScan {
        name: LexString,
        index: LexString,
        mode: HaReadMode,
        opt_where_clause: Option<Expr>,
        opt_limit_clause: Option<Box<PtLimitClause>>,
    },
    IndexRangeScan {
        name: LexString,
        index: LexString,
        mode: HaRkeyFunction,
        keypart_values: Args,
        opt_where_clause: Option<Expr>,
        opt_limit_clause: Option<Box<PtLimitClause>>,
    },
}

/// `PT_install_component_set_element`: `SET [GLOBAL|PERSIST] a.b = value`
#[derive(Clone, Debug)]
pub struct InstallComponentSetElement {
    pub type_: VarType,
    pub opt_prefix: Option<LexString>,
    pub name: LexString,
    pub expr: Expr,
}

/// `Sql_cmd_clone`
#[derive(Clone, Debug)]
pub enum CloneStatement {
    /// In `character_set_filesystem`, like the other directory.
    Local { data_dir: LexString },
    Instance {
        /// With the password in `first_factor_auth_info`.
        user: Box<LexUser>,
        port: u64,
        data_dir: Option<LexString>,
        ssl_type: SslType,
    },
}
