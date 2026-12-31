// Copyright (c) 2013, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/parse_tree_nodes.h: the statements that change rows.

//! `INSERT`, `REPLACE`, `UPDATE`, `DELETE`, `LOAD`.

use crate::lex_string::LexString;
use crate::parse_location::Pos;
use crate::parse_tree_hints::PtHintList;
use crate::parse_tree_items::{Args, Expr, PtString};
use crate::parse_tree_nodes::*;
use strings::CharsetInfo;

/// `thr_lock_type`, those that a statement asks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LockOption {
    /// `TL_READ`: `READ LOCAL`
    Read,
    /// `TL_READ_NO_INSERT`
    ReadNoInsert,
    /// `TL_WRITE_CONCURRENT_DEFAULT`: an `INSERT` without an option.
    WriteConcurrentDefault,
    /// `TL_WRITE_DEFAULT`
    WriteDefault,
    /// `TL_WRITE_LOW_PRIORITY`
    WriteLowPriority,
    /// `TL_WRITE`: `HIGH_PRIORITY`
    Write,
}

/// `PT_insert`: `INSERT` and `REPLACE`
#[derive(Clone, Debug)]
pub struct PtInsert {
    pub pos: Pos,
    pub is_replace: bool,
    pub opt_hints: Option<Box<PtHintList>>,
    pub lock_option: LockOption,
    pub ignore: bool,
    pub table_ident: TableIdent,
    pub opt_use_partition: Option<Vec<LexString>>,
    /// Empty: no list was given.
    pub column_list: Args,
    pub source: InsertSource,
    /// `AS new`, with its columns; they may be empty.
    pub opt_values_table_alias: Option<LexString>,
    pub opt_values_column_list: Vec<LexString>,
    /// `ON DUPLICATE KEY UPDATE`
    pub opt_on_duplicate: Option<UpdateList>,
}

#[derive(Clone, Debug)]
pub enum InsertSource {
    /// `row_value_list`: `VALUES (...), ...`, and `SET a = 1` as one row. An empty row is `()`.
    Values(PtInsertValuesList),
    /// `insert_query_expression`
    QueryExpression(QueryExpressionBody),
}

/// `update_list`: `column_list` and `value_list`, of one length.
#[derive(Clone, Debug, Default)]
pub struct UpdateList {
    pub pos: Pos,
    pub columns: Args,
    pub values: Args,
}

/// `PT_update`
#[derive(Clone, Debug)]
pub struct PtUpdate {
    pub pos: Pos,
    pub with_clause: Option<Box<PtWithClause>>,
    pub opt_hints: Option<Box<PtHintList>>,
    pub low_priority: bool,
    pub ignore: bool,
    pub join_table_list: Vec<TableReference>,
    pub update_list: UpdateList,
    pub opt_where_clause: Option<Expr>,
    pub opt_order_clause: Option<Box<PtOrderList>>,
    /// Without an offset.
    pub opt_limit_clause: Option<Expr>,
}

// `opt_delete_options`
pub const DELETE_QUICK: u8 = 1 << 0;
pub const DELETE_LOW_PRIORITY: u8 = 1 << 1;
pub const DELETE_IGNORE: u8 = 1 << 2;

/// `PT_delete`
#[derive(Clone, Debug)]
pub struct PtDelete {
    pub pos: Pos,
    pub with_clause: Option<Box<PtWithClause>>,
    pub opt_hints: Option<Box<PtHintList>>,
    pub opt_delete_options: u8,
    pub tables: DeleteTables,
    pub opt_where_clause: Option<Expr>,
    /// Of a single table only, like the limit.
    pub opt_order_clause: Option<Box<PtOrderList>>,
    pub opt_delete_limit_clause: Option<Expr>,
}

#[derive(Clone, Debug)]
pub enum DeleteTables {
    Single {
        table_ident: TableIdent,
        opt_table_alias: Option<LexString>,
        opt_use_partition: Option<Vec<LexString>>,
    },
    /// `DELETE t1, t2 FROM joined tables`
    Multi {
        table_list: Vec<TableIdent>,
        join_table_list: Vec<TableReference>,
    },
}

impl UpdateList {
    pub(crate) fn push(&mut self, pos: Pos, elem: (Expr, Expr)) {
        self.pos = pos;
        self.columns.push(elem.0);
        self.values.push(elem.1);
    }
}

/// `INSERT ... SET`: a row.
pub(crate) fn one_row(pos: Pos, list: UpdateList) -> (Args, InsertSource) {
    let rows = PtInsertValuesList {
        pos,
        many_values: vec![list.values],
    };
    (list.columns, InsertSource::Values(rows))
}

/// `enum_filetype`, those that the grammar has.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileType {
    Text,
    Xml,
}

/// `enum_source_type`
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LoadSourceType {
    File,
    Url,
    S3,
}

/// `On_duplicate`
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum OnDuplicate {
    #[default]
    Error,
    IgnoreDup,
    ReplaceDup,
}

/// `thr_lock_type` of `LOAD`
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LoadDataLock {
    /// `TL_WRITE_DEFAULT`
    WriteDefault,
    /// `TL_WRITE_CONCURRENT_INSERT`: `CONCURRENT`
    WriteConcurrentInsert,
    /// `TL_WRITE_LOW_PRIORITY`
    WriteLowPriority,
}

/// `PT_load_table`, `Sql_cmd_load_table`
#[derive(Clone, Debug)]
pub struct PtLoadTable {
    pub pos: Pos,
    pub filetype: FileType,
    pub lock_type: LoadDataLock,
    pub is_local_file: bool,
    pub source_type: LoadSourceType,
    /// In `character_set_filesystem`.
    pub filename: LexString,
    /// `COUNT n`, or 0.
    pub file_count: u64,
    pub in_key_order: bool,
    pub on_duplicate: OnDuplicate,
    pub table: TableIdent,
    pub opt_partitions: Option<Vec<LexString>>,
    pub opt_charset: Option<&'static CharsetInfo>,
    pub compression_algorithm: Option<LexString>,
    pub opt_xml_rows_identified_by: Option<Box<PtString>>,
    pub field_separators: FieldSeparators,
    pub line_separators: LineSeparators,
    /// `IGNORE n LINES`
    pub ignore_lines: u64,
    /// Columns and `UserVarAsOutParam`.
    pub fields_or_vars: Args,
    pub set_list: LoadDataSetList,
    /// 0: not given, like `memory_size`.
    pub parallel: u64,
    pub memory_size: u64,
    /// `ALGORITHM = BULK`
    pub is_bulk_operation: bool,
}

/// `opt_load_data_set_spec`
#[derive(Clone, Debug, Default)]
pub struct LoadDataSetList {
    pub set_vars: Args,
    pub set_exprs: Args,
    /// The texts from the `=` to the end of the expression. They name the expressions, and the binary log has them.
    pub set_expr_strs: Vec<LexString>,
}

impl LoadDataSetList {
    pub(crate) fn push(&mut self, elem: LoadDataSetElem) {
        self.set_vars.push(elem.0);
        self.set_exprs.push(elem.1);
        self.set_expr_strs.push(elem.2);
    }
}

/// `load_data_set_elem`
pub(crate) type LoadDataSetElem = (Expr, Expr, LexString);
