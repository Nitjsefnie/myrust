// Copyright (c) 2013, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/parse_tree_nodes.h: tables, indexes, views, databases.

//! `CREATE`, `ALTER` and `DROP` of tables, indexes, views and databases.

use crate::error::Reported;
use crate::lex_string::LexString;
use crate::lex_user::LexUser;
use crate::parse_location::{Pos, SymbolLocation};
use crate::parse_tree_admin::MiFlags;
use crate::parse_tree_column_attrs::PtFieldDef;
use crate::parse_tree_dml::OnDuplicate;
use crate::parse_tree_items::{Expr, PtString};
use crate::parse_tree_nodes::*;
use crate::parse_tree_partitions::{PtPartDefinition, PtPartition};
use crate::reported;
use errors::*;
use strings::CharsetInfo;

/// `PT_create_table_stmt`
#[derive(Clone, Debug)]
pub struct PtCreateTableStmt {
    pub pos: Pos,
    pub table_type: TableType,
    pub only_if_not_exists: bool,
    pub table_name: TableIdent,
    pub definition: CreateTableDefinition,
}

impl PtCreateTableStmt {
    /// `HA_CREATE_INFO::m_transactional_ddl`: the option START TRANSACTION
    pub fn is_transactional(&self) -> bool {
        let CreateTableDefinition::Elements(elements) = &self.definition else {
            return false;
        };
        let mut options = elements.opt_create_table_options.iter();
        options.any(|o| matches!(o, PtCreateTableOption::StartTransaction))
    }
}

/// `TABLE_TYPE_NORMAL`, `TABLE_TYPE_TEMPORARY`, `TABLE_TYPE_EXTERNAL`
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TableType {
    #[default]
    Normal,
    Temporary,
    External,
}

#[derive(Clone, Debug)]
pub enum CreateTableDefinition {
    Elements(Box<CreateTableElements>),
    /// `LIKE t`
    Like(TableIdent),
}

#[derive(Clone, Debug, Default)]
pub struct CreateTableElements {
    /// `None`: no list, only `SELECT`.
    pub opt_table_element_list: Option<Vec<PtTableElement>>,
    /// The parenthesis after the list: where the columns end and the options begin.
    pub columns_end_pos: Pos,
    pub opt_create_table_options: Vec<PtCreateTableOption>,
    pub opt_partitioning: Option<Box<PtPartition>>,
    /// What a row of the query with a duplicate key does.
    pub on_duplicate: OnDuplicate,
    pub opt_query_expression: Option<QueryExpressionBody>,
}

/// `PT_table_element`
#[derive(Clone, Debug)]
pub enum PtTableElement {
    Column(Box<PtColumnDef>),
    Constraint(Box<PtTableConstraintDef>),
}

/// `PT_column_def`
#[derive(Clone, Debug)]
pub struct PtColumnDef {
    pub pos: Pos,
    pub field_ident: LexString,
    pub field_def: PtFieldDef,
    /// `REFERENCES`
    pub opt_column_constraint: Option<Box<PtForeignKeyDefinition>>,
    /// Of `ALTER TABLE ... ADD COLUMN` only.
    pub opt_place: OptPlace,
}

/// `opt_place`
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum OptPlace {
    #[default]
    None,
    First,
    After(LexString),
}

/// `PT_table_constraint_def`
#[derive(Clone, Debug)]
pub enum PtTableConstraintDef {
    InlineIndex(PtInlineIndexDefinition),
    ForeignKey(PtForeignKeyDefinition),
    Check(PtCheckConstraint),
}

/// `keytype`
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyType {
    Primary,
    Unique,
    Multiple,
    Fulltext,
    Spatial,
}

/// `ha_key_alg`, those that a statement can name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HaKeyAlg {
    Btree,
    Rtree,
    Hash,
}

/// `PT_inline_index_definition`
#[derive(Clone, Debug)]
pub struct PtInlineIndexDefinition {
    pub pos: Pos,
    pub keytype: KeyType,
    pub name: Option<LexString>,
    pub type_: Option<HaKeyAlg>,
    pub columns: Vec<PtKeyPartSpecification>,
    pub options: Vec<PtIndexOption>,
}

/// `PT_key_part_specification`
#[derive(Clone, Debug)]
pub struct PtKeyPartSpecification {
    pub pos: Pos,
    pub part: KeyPart,
    /// `NotRelevant`: none is given.
    pub order: EnumOrder,
}

#[derive(Clone, Debug)]
pub enum KeyPart {
    Column {
        column_name: LexString,
        /// 0: the whole column.
        prefix_length: u32,
    },
    Expression(Expr),
}

/// `PT_base_index_option` and the classes made from it.
#[derive(Clone, Debug)]
pub enum PtIndexOption {
    /// `PT_block_size`
    BlockSize(u64),
    Comment(LexString),
    /// `VISIBLE`
    Visibility(bool),
    EngineAttribute(LexString),
    SecondaryEngineAttribute(LexString),
    /// `PT_fulltext_index_parser_name`: a plugin that may not be there.
    FulltextIndexParserName(LexString),
    /// `PT_index_type`
    IndexType(HaKeyAlg),
}

/// `PT_foreign_key_definition`
#[derive(Clone, Debug)]
pub struct PtForeignKeyDefinition {
    pub pos: Pos,
    pub constraint_name: Option<LexString>,
    pub key_name: Option<LexString>,
    /// Empty: it stands at the column.
    pub columns: Vec<PtKeyPartSpecification>,
    pub references: References,
}

/// `references`
#[derive(Clone, Debug)]
pub struct References {
    pub referenced_table: TableIdent,
    pub ref_list: Vec<LexString>,
    pub fk_match_option: FkMatchOpt,
    pub fk_update_opt: FkOption,
    pub fk_delete_opt: FkOption,
}

/// `fk_match_opt`
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FkMatchOpt {
    Undef,
    Full,
    Partial,
    Simple,
}

/// `fk_option`
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FkOption {
    Undef,
    Restrict,
    Cascade,
    SetNull,
    NoAction,
    Default,
}

/// `PT_check_constraint`, `Sql_check_constraint_spec`
#[derive(Clone, Debug)]
pub struct PtCheckConstraint {
    pub name: Option<LexString>,
    pub check_expr: Expr,
    pub is_enforced: bool,
}

/// `Ternary_option`
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TernaryOption {
    #[default]
    Default,
    On,
    Off,
}

/// `row_type`
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RowType {
    Default,
    Fixed,
    Dynamic,
    Compressed,
    Redundant,
    Compact,
}

/// `ha_storage_media`
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StorageMedia {
    Default,
    Disk,
    Memory,
}

/// `INSERT_METHOD` of a `MERGE` table
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MergeInsert {
    Disabled,
    ToFirst,
    ToLast,
}

/// `PT_create_table_option` and the classes made from it.
#[derive(Clone, Debug)]
pub enum PtCreateTableOption {
    Engine(LexString),
    /// `None`: `NULL`
    SecondaryEngine(Option<LexString>),
    MaxRows(u64),
    MinRows(u64),
    AvgRowLength(u32),
    Password(LexString),
    Comment(LexString),
    Compress(LexString),
    Encryption(LexString),
    AutoIncrement(u64),
    PackKeys(TernaryOption),
    StatsAutoRecalc(TernaryOption),
    StatsPersistent(TernaryOption),
    /// 0: `DEFAULT`
    StatsStablePages(u16),
    Checksum(u64),
    DelayKeyWrite(u64),
    RowFormat(RowType),
    Union(Vec<TableIdent>),
    DefaultCharset(&'static CharsetInfo),
    DefaultCollation(&'static CharsetInfo),
    InsertMethod(MergeInsert),
    DataDirectory(LexString),
    IndexDirectory(LexString),
    Tablespace(LexString),
    Storage(StorageMedia),
    Connection(LexString),
    KeyBlockSize(u16),
    StartTransaction,
    EngineAttribute(LexString),
    SecondaryEngineAttribute(LexString),
    TsAutoextendSize(u64),
    ExternalFileFormat(Box<ExternalFileFormat>),
    ExternalFiles(Vec<PtFileAttributes>),
    AllowMissingFiles(TernaryOption),
    VerifyKeyConstraints(TernaryOption),
    StrictLoad(TernaryOption),
    AutoRefresh(TernaryOption),
    /// `None`: `NONE`
    AutoRefreshEventSource(Option<LexString>),
}

/// `PT_create_external_file_format`
#[derive(Clone, Debug)]
pub struct ExternalFileFormat {
    pub file_info: FileInformation,
    pub field_term: FieldSeparators,
    pub line_term: LineSeparators,
    pub ignore_lines: u64,
}

/// `PT_file_attributes`
#[derive(Clone, Debug, Default)]
pub struct PtFileAttributes {
    pub uri: Option<Box<PtString>>,
    pub name: Option<Box<PtString>>,
    pub pattern: Option<Box<PtString>>,
    pub prefix: Option<Box<PtString>>,
    pub allow_missing_files: TernaryOption,
    pub strict_load: TernaryOption,
}

impl PtFileAttributes {
    /// `merge_attributes`
    pub(crate) fn merge(&mut self, attr: PtFileAttributes) {
        let ternary = |mine: &mut TernaryOption, other| {
            if other != TernaryOption::Default {
                *mine = other;
            }
        };
        set(&mut self.uri, attr.uri);
        set(&mut self.name, attr.name);
        set(&mut self.pattern, attr.pattern);
        set(&mut self.prefix, attr.prefix);
        ternary(&mut self.allow_missing_files, attr.allow_missing_files);
        ternary(&mut self.strict_load, attr.strict_load);
    }
}

/// `PT_create_index_stmt`
#[derive(Clone, Debug)]
pub struct PtCreateIndexStmt {
    pub pos: Pos,
    pub keytype: KeyType,
    pub name: LexString,
    pub type_: Option<HaKeyAlg>,
    pub table_ident: TableIdent,
    pub columns: Vec<PtKeyPartSpecification>,
    pub options: Vec<PtIndexOption>,
    pub flags: AlterFlags,
}

/// `PT_drop_index_stmt`
#[derive(Clone, Debug)]
pub struct PtDropIndexStmt {
    pub index_name: LexString,
    pub table_ident: TableIdent,
    pub flags: AlterFlags,
}

/// `Alter_info::enum_alter_table_algorithm`
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AlterTableAlgorithm {
    #[default]
    Default,
    Inplace,
    Instant,
    Copy,
}

/// `Alter_info::enum_alter_table_lock`
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AlterTableLock {
    #[default]
    Default,
    None,
    Shared,
    Exclusive,
}

/// `Alter_info::enum_with_validation`
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum WithValidation {
    #[default]
    Default,
    With,
    Without,
}

/// `Algo_and_lock_and_validation`: `None` is not given. MySQL's `get_or_default()` is `unwrap_or_default()`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AlterFlags {
    pub algo: Option<AlterTableAlgorithm>,
    pub lock: Option<AlterTableLock>,
    pub validation: Option<WithValidation>,
}

impl AlterFlags {
    /// What `x` has wins.
    pub(crate) fn merge(&mut self, x: AlterFlags) {
        self.algo = x.algo.or(self.algo);
        self.lock = x.lock.or(self.lock);
        self.validation = x.validation.or(self.validation);
    }

    pub(crate) fn algo(algo: AlterTableAlgorithm) -> AlterFlags {
        AlterFlags {
            algo: Some(algo),
            ..Default::default()
        }
    }

    pub(crate) fn lock(lock: AlterTableLock) -> AlterFlags {
        AlterFlags {
            lock: Some(lock),
            ..Default::default()
        }
    }
}

/// `PT_alter_table_stmt`, `PT_alter_table_standalone_stmt`
#[derive(Clone, Debug)]
pub struct PtAlterTableStmt {
    pub pos: Pos,
    pub table_name: TableIdent,
    pub flags: AlterFlags,
    pub actions: AlterTableActions,
}

#[derive(Clone, Debug)]
pub enum AlterTableActions {
    List(Vec<PtDdlTableOption>),
    /// An action that goes with no other one.
    Standalone(Box<PtAlterTableStandaloneAction>),
}

/// `PT_ddl_table_option`: `PT_alter_table_action` or `PT_create_table_option`.
#[derive(Clone, Debug)]
pub enum PtDdlTableOption {
    AddColumn(Box<PtColumnDef>),
    /// `ADD (a INT, b INT, KEY (a))`
    AddColumns(Vec<PtTableElement>),
    AddConstraint(Box<PtTableConstraintDef>),
    /// `CHANGE`, and `MODIFY`, where both names are the same.
    ChangeColumn(Box<PtAlterTableChangeColumn>),
    DropColumn(LexString),
    DropForeignKey(LexString),
    /// `DROP PRIMARY KEY` has the name `PRIMARY`.
    DropKey(LexString),
    DropCheckConstraint(LexString),
    DropConstraint(LexString),
    EnableKeys(bool),
    /// `None`: `DROP DEFAULT`
    SetDefault {
        name: LexString,
        expr_pos: Pos,
        expr: Option<Expr>,
    },
    /// `None`: `DROP MASKING POLICY`
    SetMaskingPolicyName {
        name: LexString,
        policy_name: Option<LexString>,
    },
    ColumnVisibility {
        name: LexString,
        is_visible: bool,
    },
    IndexVisible {
        name: LexString,
        is_visible: bool,
    },
    EnforceCheckConstraint {
        name: LexString,
        is_enforced: bool,
    },
    EnforceConstraint {
        name: LexString,
        is_enforced: bool,
    },
    Rename(Box<TableIdent>),
    RenameKey {
        from: LexString,
        to: LexString,
    },
    RenameColumn {
        from: LexString,
        to: LexString,
    },
    /// Without a character set: that of the database, `collation_database`.
    ConvertToCharset {
        charset: Option<&'static CharsetInfo>,
        collation: Option<&'static CharsetInfo>,
    },
    Force,
    Order(Box<PtOrderList>),
    PartitionBy(Box<PtPartition>),
    RemovePartitioning,
    Option(PtCreateTableOption),
}

/// `PT_alter_table_change_column`
#[derive(Clone, Debug)]
pub struct PtAlterTableChangeColumn {
    pub pos: Pos,
    pub old_name: LexString,
    pub new_name: LexString,
    pub field_def: PtFieldDef,
    pub opt_place: OptPlace,
}

/// `PT_alter_table_standalone_action` and the classes made from it. `names` of `None` is `ALL`.
#[derive(Clone, Debug)]
pub enum PtAlterTableStandaloneAction {
    DiscardTablespace,
    ImportTablespace,
    AddPartition {
        no_write_to_binlog: bool,
    },
    AddPartitionDefList {
        no_write_to_binlog: bool,
        def_list: Vec<PtPartDefinition>,
    },
    AddPartitionNum {
        no_write_to_binlog: bool,
        num_parts: u64,
    },
    DropPartition {
        partitions: Vec<LexString>,
    },
    RebuildPartition {
        no_write_to_binlog: bool,
        names: Option<Vec<LexString>>,
    },
    OptimizePartition {
        no_write_to_binlog: bool,
        names: Option<Vec<LexString>>,
    },
    AnalyzePartition {
        no_write_to_binlog: bool,
        names: Option<Vec<LexString>>,
    },
    CheckPartition {
        names: Option<Vec<LexString>>,
        options: MiFlags,
    },
    RepairPartition {
        no_write_to_binlog: bool,
        names: Option<Vec<LexString>>,
        options: MiFlags,
    },
    CoalescePartition {
        no_write_to_binlog: bool,
        num_parts: u64,
    },
    TruncatePartition {
        names: Option<Vec<LexString>>,
    },
    ReorganizePartition {
        no_write_to_binlog: bool,
    },
    ReorganizePartitionInto {
        no_write_to_binlog: bool,
        partition_names: Vec<LexString>,
        into: Vec<PtPartDefinition>,
    },
    ExchangePartition {
        partition_name: LexString,
        table_name: TableIdent,
        validation: WithValidation,
    },
    DiscardPartitionTablespace {
        names: Option<Vec<LexString>>,
    },
    ImportPartitionTablespace {
        names: Option<Vec<LexString>>,
    },
    SecondaryLoad {
        validation_only: Option<ValidationRows>,
        guided: WithValidation,
        opt_use_partition: Option<Vec<LexString>>,
    },
    SecondaryUnload {
        opt_use_partition: Option<Vec<LexString>>,
    },
}

/// `VALIDATE n ROWS ONLY`
#[derive(Clone, Debug)]
pub enum ValidationRows {
    /// `Item_uint(ULLONG_MAX)`
    All,
    Limit(Expr),
}

/// `CREATE DATABASE`, `ALTER DATABASE`
#[derive(Clone, Debug, Default)]
pub struct DatabaseOptions {
    /// `create_info->default_table_charset`: the collation, or the default one of the character set.
    pub default_table_charset: Option<&'static CharsetInfo>,
    /// `HA_CREATE_USED_DEFAULT_CHARSET`, which a collation sets too.
    pub used_default_charset: bool,
    /// `HA_CREATE_USED_DEFAULT_COLLATE`
    pub used_default_collate: bool,
    /// `ENCRYPTION`: `Y` or `N`, in either case.
    pub encrypt_type: Option<LexString>,
    /// `schema_read_only`: of `ALTER DATABASE`.
    pub read_only: Option<bool>,
}

/// One option of a database.
#[derive(Clone, Debug)]
pub enum DatabaseOption {
    Collation(&'static CharsetInfo),
    Charset(&'static CharsetInfo),
    Encryption(LexString),
    ReadOnly(TernaryOption),
}

/// `set_default_charset`
pub(crate) fn conflicting_charsets(a: &CharsetInfo, b: &CharsetInfo) -> Reported {
    reported!(
        ER_CONFLICTING_DECLARATIONS,
        "CHARACTER SET ",
        a.csname,
        "CHARACTER SET ",
        b.csname
    )
}

impl DatabaseOptions {
    pub(crate) fn add(&mut self, option: DatabaseOption) -> Result<(), Reported> {
        match option {
            DatabaseOption::Charset(cs) => {
                if let Some(old) = self.default_table_charset
                    && self.used_default_charset
                    && old.csname != cs.csname
                {
                    return Err(conflicting_charsets(old, cs));
                }
                if !self.used_default_collate {
                    self.default_table_charset = Some(cs);
                }
                self.used_default_charset = true;
            }
            DatabaseOption::Collation(collation) => {
                self.default_table_charset = Some(merge_charset_and_collation(self.default_table_charset, collation)?);
                self.used_default_charset = true;
                self.used_default_collate = true;
            }
            DatabaseOption::Encryption(value) => {
                if !value.eq_ignore_ascii_case(b"Y") && !value.eq_ignore_ascii_case(b"N") {
                    return Err(reported!(ER_WRONG_VALUE, "argument (should be Y or N)", &value));
                }
                self.encrypt_type = Some(value);
            }
            DatabaseOption::ReadOnly(value) => {
                let read_only = value == TernaryOption::On;
                if self.read_only.is_some_and(|old| old != read_only) {
                    return Err(reported!(
                        ER_CONFLICTING_DECLARATIONS,
                        "READ ONLY",
                        "=0",
                        "READ ONLY",
                        "=1"
                    ));
                }
                self.read_only = Some(read_only);
            }
        }
        Ok(())
    }
}

/// `merge_charset_and_collation`
pub(crate) fn merge_charset_and_collation(
    charset: Option<&'static CharsetInfo>,
    collation: &'static CharsetInfo,
) -> Result<&'static CharsetInfo, Reported> {
    match charset {
        Some(cs) if cs.csname != collation.csname => Err(reported!(
            ER_COLLATION_CHARSET_MISMATCH,
            collation.m_coll_name,
            cs.csname
        )),
        _ => Ok(collation),
    }
}

/// `enum_view_create_mode`
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ViewCreateMode {
    #[default]
    CreateNew,
    Alter,
    CreateOrReplace,
}

/// `enum_view_algorithm`
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ViewAlgorithm {
    #[default]
    Undefined,
    Temptable,
    Merge,
}

/// `VIEW_SUID_*`
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ViewSuid {
    #[default]
    Default,
    Invoker,
    Definer,
}

/// `VIEW_CHECK_*`: `WITH CHECK OPTION`
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ViewCheck {
    #[default]
    None,
    Local,
    Cascaded,
}

/// `CREATE VIEW` and `ALTER VIEW`: what `LEX::create_view_*` hold.
#[derive(Clone, Debug)]
pub struct CreateView {
    pub mode: ViewCreateMode,
    pub algorithm: ViewAlgorithm,
    pub materialization: bool,
    pub suid: ViewSuid,
    /// `enum_view_type::JSON_DUALITY_VIEW`
    pub is_json_duality_view: bool,
    /// `None`: no `DEFINER` was given.
    pub definer: Option<Box<LexUser>>,
    pub if_not_exists: bool,
    pub table_ident: TableIdent,
    /// `data` alone for a JSON duality view.
    pub column_names: Vec<LexString>,
    pub query_expression: QueryExpressionBody,
    pub check: ViewCheck,
    /// `create_view_query_block`: the text of the query, `WITH CHECK OPTION` included, in the text without comments. MySQL
    /// strips the space at its ends.
    pub query_block: SymbolLocation,
}
