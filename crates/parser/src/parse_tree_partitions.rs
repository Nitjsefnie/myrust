// Copyright (c) 2006, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/parse_tree_partitions.h and sql/parse_tree_partitions.cc.

//! `PARTITION BY`, and the checks of its shape.

use crate::error::{ErrorArg, Message, Reported};
use crate::lex_string::LexString;
use crate::parse_location::Pos;
use crate::parse_tree_helpers::{any_expr, c_str, is_longer_than};
use crate::parse_tree_items::{Expr, FuncClass, FuncDecClass, PtExpr, PtExprKind};
use crate::reported;
use crate::sql_parse::Parser;
use errors::*;

const NAME_CHAR_LEN: usize = 64;
const MAX_REF_PARTS: usize = 16;

/// `PT_partition`
#[derive(Clone, Debug)]
pub struct PtPartition {
    pub pos: Pos,
    pub part_type_def: PtPartTypeDef,
    /// `PARTITIONS n`, or 0.
    pub opt_num_parts: u64,
    pub opt_sub_part: Option<PtSubPartition>,
    pub part_defs_pos: Pos,
    pub part_defs: Option<Vec<PtPartDefinition>>,
}

/// `PT_part_type_def` and the classes made from it.
#[derive(Clone, Debug)]
pub enum PtPartTypeDef {
    Key {
        is_linear: bool,
        key_algo: KeyAlgorithm,
        /// `None`: `KEY ()`, the primary key.
        opt_columns: Option<Vec<LexString>>,
    },
    /// The position of an expression is that of its parentheses' contents: its text is stored.
    Hash {
        is_linear: bool,
        expr_pos: Pos,
        expr: Expr,
    },
    RangeExpr {
        expr_pos: Pos,
        expr: Expr,
    },
    RangeColumns {
        columns: Vec<LexString>,
    },
    ListExpr {
        expr_pos: Pos,
        expr: Expr,
    },
    ListColumns {
        columns: Vec<LexString>,
    },
}

/// `enum_key_algorithm`
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum KeyAlgorithm {
    None = 0,
    V51 = 1,
    V55 = 2,
}

/// `PT_sub_partition`
#[derive(Clone, Debug)]
pub struct PtSubPartition {
    pub pos: Pos,
    pub is_linear: bool,
    pub by: SubPartitionBy,
    /// `SUBPARTITIONS n`, or 0.
    pub opt_num_subparts: u64,
}

#[derive(Clone, Debug)]
pub enum SubPartitionBy {
    /// `PT_sub_partition_by_hash`
    Hash { hash_pos: Pos, hash: Expr },
    /// `PT_sub_partition_by_key`
    Key {
        key_algo: KeyAlgorithm,
        field_names: Vec<LexString>,
    },
}

/// `PT_part_definition`
#[derive(Clone, Debug)]
pub struct PtPartDefinition {
    pub pos: Pos,
    /// Of the name; MySQL takes the symbol before the definition (`errpos`).
    pub errpos: Pos,
    pub name: LexString,
    pub values: PartValues,
    pub values_pos: Pos,
    pub opt_part_options: Vec<PtPartitionOption>,
    pub opt_sub_partitions: Option<Vec<PtSubpartition>>,
    pub sub_partitions_pos: Pos,
}

/// `opt_part_values`
#[derive(Clone, Debug)]
pub enum PartValues {
    /// No `VALUES`: `partition_type::HASH`
    None,
    /// `VALUES LESS THAN (...)`; `None` is `MAXVALUE` without parentheses.
    LessThan(Option<PtPartValueItemListParen>),
    /// `PT_part_values_in_item`: `VALUES IN (1, 2)`
    InItem {
        errpos: Pos,
        item: PtPartValueItemListParen,
    },
    /// `PT_part_values_in_list`: `VALUES IN ((1, 2), (3, 4))`
    InList {
        errpos: Pos,
        list: Vec<PtPartValueItemListParen>,
    },
}

/// `PT_part_value_item_list_paren`
#[derive(Clone, Debug)]
pub struct PtPartValueItemListParen {
    pub pos: Pos,
    pub values: Vec<PtPartValueItem>,
    pub paren_pos: Pos,
}

/// `PT_part_value_item`
#[derive(Clone, Debug)]
pub struct PtPartValueItem {
    pub pos: Pos,
    /// `None`: `MAXVALUE`
    pub expr: Option<Expr>,
}

/// `PT_subpartition`
#[derive(Clone, Debug)]
pub struct PtSubpartition {
    pub pos: Pos,
    pub errpos: Pos,
    pub name: LexString,
    pub options: Vec<PtPartitionOption>,
}

/// `PT_partition_option` and the classes made from it.
#[derive(Clone, Debug)]
pub enum PtPartitionOption {
    Tablespace(LexString),
    Engine(LexString),
    Nodegroup(u64),
    MaxRows(u64),
    MinRows(u64),
    DataDirectory(LexString),
    IndexDirectory(LexString),
    Comment(LexString),
}

/// `partition_type`
#[derive(Clone, Copy, PartialEq, Eq)]
enum PartitionType {
    None,
    Range,
    Hash,
    List,
}

/// What of `partition_info` and `Partition_parse_context` the checks look at.
struct PartitionParseContext {
    part_type: PartitionType,
    column_list: bool,
    /// 0: not known.
    num_columns: usize,
    num_subparts: u64,
    use_default_subpartitions: bool,
    partitions: usize,
    is_add_or_reorganize_partition: bool,
    curr_list_object: usize,
}

type Result<T> = std::result::Result<T, Reported>;

impl PartitionParseContext {
    fn new(is_add_or_reorganize_partition: bool) -> Self {
        PartitionParseContext {
            part_type: PartitionType::None,
            column_list: false,
            num_columns: 0,
            num_subparts: 0,
            use_default_subpartitions: true,
            partitions: 0,
            is_add_or_reorganize_partition,
            curr_list_object: 0,
        }
    }

    /// `Parser_partition_info::add_column_value`
    fn add_column_value(&mut self) -> Result<()> {
        let most = if self.num_columns != 0 {
            self.num_columns
        } else {
            MAX_REF_PARTS
        };
        if self.curr_list_object < most {
            self.curr_list_object += 1;
            return Ok(());
        }
        if self.num_columns == 0 && self.part_type == PartitionType::List {
            // More values than columns can be: it is a list of values of one column.
            self.num_columns = 1;
            self.curr_list_object = 1;
            return Ok(());
        }
        Err(match (self.column_list, self.part_type) {
            (true, _) => reported!(ER_PARTITION_COLUMN_LIST_ERROR),
            (_, PartitionType::Range) => reported!(ER_TOO_MANY_VALUES_ERROR, "RANGE"),
            _ => reported!(ER_TOO_MANY_VALUES_ERROR, "LIST"),
        })
    }

    fn is_list_of_one_column(&self) -> bool {
        self.part_type == PartitionType::List && self.num_columns == 1
    }
}

impl Parser<'_> {
    fn partition_error(&self, pos: Pos, code: u32, args: Vec<ErrorArg>) -> Reported {
        let text = ErrorArg::Message(Box::new(Message::new(code, args)));
        self.lip.parse_error_at(pos.raw.start, text)
    }

    /// `PT_partition::do_contextualize`: what it refuses without looking at the values.
    pub(crate) fn check_partition(&self, partition: &PtPartition) -> Result<()> {
        let mut pc = PartitionParseContext::new(false);
        let (part_type, columns) = match &partition.part_type_def {
            PtPartTypeDef::Key { opt_columns, .. } => (PartitionType::Hash, opt_columns.as_ref()),
            PtPartTypeDef::Hash { .. } => (PartitionType::Hash, None),
            PtPartTypeDef::RangeExpr { .. } => (PartitionType::Range, None),
            PtPartTypeDef::RangeColumns { columns } => (PartitionType::Range, Some(columns)),
            PtPartTypeDef::ListExpr { .. } => (PartitionType::List, None),
            PtPartTypeDef::ListColumns { columns } => (PartitionType::List, Some(columns)),
        };
        pc.part_type = part_type;
        pc.column_list = matches!(
            partition.part_type_def,
            PtPartTypeDef::RangeColumns { .. } | PtPartTypeDef::ListColumns { .. }
        );
        pc.num_columns = match (&partition.part_type_def, columns) {
            (_, Some(columns)) if columns.len() > MAX_REF_PARTS => {
                return Err(reported!(
                    ER_TOO_MANY_PARTITION_FUNC_FIELDS_ERROR,
                    "list of partition fields"
                ));
            }
            (_, Some(columns)) => columns.len(),
            (PtPartTypeDef::Key { .. }, None) => 0,
            _ => 1,
        };
        if let PtPartTypeDef::Hash { expr_pos, expr, .. }
        | PtPartTypeDef::RangeExpr { expr_pos, expr }
        | PtPartTypeDef::ListExpr { expr_pos, expr } = &partition.part_type_def
        {
            self.no_subquery(expr)?;
            self.check_part_expr(*expr_pos, expr)?;
        }
        if let Some(sub_part) = &partition.opt_sub_part {
            match &sub_part.by {
                SubPartitionBy::Hash { hash_pos, hash } => self.check_part_expr(*hash_pos, hash)?,
                SubPartitionBy::Key { field_names, .. } if field_names.len() > MAX_REF_PARTS => {
                    return Err(reported!(
                        ER_TOO_MANY_PARTITION_FUNC_FIELDS_ERROR,
                        "list of subpartition fields"
                    ));
                }
                SubPartitionBy::Key { .. } => {}
            }
            pc.num_subparts = sub_part.opt_num_subparts;
        }
        let Some(part_defs) = &partition.part_defs else {
            return match part_type {
                PartitionType::Range => Err(reported!(ER_PARTITIONS_MUST_BE_DEFINED_ERROR, "RANGE")),
                PartitionType::List => Err(reported!(ER_PARTITIONS_MUST_BE_DEFINED_ERROR, "LIST")),
                _ => Ok(()),
            };
        };
        part_defs
            .iter()
            .try_for_each(|def| self.check_part_definition(def, &mut pc))?;
        if partition.opt_num_parts != 0 && partition.opt_num_parts != part_defs.len() as u64 {
            return Err(self.partition_error(partition.part_defs_pos, ER_PARTITION_WRONG_NO_PART_ERROR, vec![]));
        }
        Ok(())
    }

    /// `LEX::safe_to_cache_query`: an expression whose value may be another one for the same row.
    fn check_part_expr(&self, pos: Pos, expr: &Expr) -> Result<()> {
        match any_expr(expr, |e| !is_safe_to_cache(e)) {
            true => Err(self.partition_error(pos, ER_WRONG_EXPR_IN_PARTITION_FUNC_ERROR, vec![])),
            false => Ok(()),
        }
    }

    /// The definitions of `ADD PARTITION` and `REORGANIZE PARTITION`.
    pub(crate) fn check_part_def_list(&self, list: &[PtPartDefinition]) -> Result<()> {
        let mut pc = PartitionParseContext::new(true);
        list.iter().try_for_each(|def| self.check_part_definition(def, &mut pc))
    }

    /// `PT_part_definition::do_contextualize`
    fn check_part_definition(&self, def: &PtPartDefinition, pc: &mut PartitionParseContext) -> Result<()> {
        pc.partitions += 1;
        pc.curr_list_object = 0;
        check_partition_name(&def.name)?;
        let wanted = match def.values {
            PartValues::None => PartitionType::Hash,
            PartValues::LessThan(_) => PartitionType::Range,
            PartValues::InItem { .. } | PartValues::InList { .. } => PartitionType::List,
        };
        match (pc.part_type, wanted) {
            (PartitionType::None, _) => pc.part_type = wanted,
            (is, wanted) if is == wanted => {}
            (is, PartitionType::Hash) => {
                let (what, values) = match is {
                    PartitionType::Range => ("RANGE", "LESS THAN"),
                    _ => ("LIST", "IN"),
                };
                let args = vec![what.into(), values.into()];
                return Err(self.partition_error(def.errpos, ER_PARTITION_REQUIRES_VALUES_ERROR, args));
            }
            (_, PartitionType::Range) => {
                return Err(reported!(ER_PARTITION_WRONG_VALUES_ERROR, "RANGE", "LESS THAN"));
            }
            _ => return Err(reported!(ER_PARTITION_WRONG_VALUES_ERROR, "LIST", "IN")),
        }
        match &def.values {
            PartValues::None => {}
            PartValues::LessThan(None) => {
                if pc.num_columns > 1 {
                    return Err(self.partition_error(def.values_pos, ER_PARTITION_COLUMN_LIST_ERROR, vec![]));
                }
                pc.num_columns = 1;
                pc.curr_list_object = 1;
            }
            PartValues::LessThan(Some(values)) => self.check_part_value_item_list(values, pc)?,
            PartValues::InItem { errpos, item } => {
                self.check_part_value_item_list(item, pc)?;
                if pc.num_columns != 1 {
                    if !pc.is_add_or_reorganize_partition || pc.num_columns == 0 || pc.num_columns > MAX_REF_PARTS {
                        return Err(self.partition_error(*errpos, ER_PARTITION_COLUMN_LIST_ERROR, vec![]));
                    }
                    pc.num_columns = 1;
                }
            }
            PartValues::InList { errpos, list } => {
                list.iter()
                    .try_for_each(|item| self.check_part_value_item_list(item, pc))?;
                if pc.num_columns < 2 {
                    return Err(self.partition_error(*errpos, ER_ROW_SINGLE_PARTITION_FIELD_ERROR, vec![]));
                }
            }
        }
        let wrong_number = || self.partition_error(def.sub_partitions_pos, ER_PARTITION_WRONG_NO_SUBPART_ERROR, vec![]);
        let Some(sub_partitions) = &def.opt_sub_partitions else {
            // The first partition has definitions of its subpartitions, this one has none.
            return match pc.num_subparts != 0 && !pc.use_default_subpartitions {
                true => Err(wrong_number()),
                false => Ok(()),
            };
        };
        for sub_partition in sub_partitions {
            if pc.use_default_subpartitions && pc.partitions >= 2 {
                return Err(self.partition_error(sub_partition.errpos, ER_PARTITION_WRONG_NO_SUBPART_ERROR, vec![]));
            }
            check_partition_name(&sub_partition.name)?;
            pc.use_default_subpartitions = false;
        }
        let count = sub_partitions.len() as u64;
        match pc.num_subparts {
            0 if pc.partitions > 1 => Err(wrong_number()),
            0 => {
                pc.num_subparts = count;
                Ok(())
            }
            n if n == count => Ok(()),
            _ => Err(wrong_number()),
        }
    }

    /// `PT_part_value_item_list_paren::do_contextualize`
    fn check_part_value_item_list(
        &self,
        list: &PtPartValueItemListParen,
        pc: &mut PartitionParseContext,
    ) -> Result<()> {
        if !pc.is_list_of_one_column() {
            pc.curr_list_object = 0;
        }
        for value in &list.values {
            match &value.expr {
                Some(expr) => self.check_part_expr(value.pos, expr)?,
                None if pc.part_type == PartitionType::List => {
                    return Err(self.partition_error(value.pos, ER_MAXVALUE_IN_VALUES_IN, vec![]));
                }
                None => {}
            }
            if pc.is_list_of_one_column() {
                pc.curr_list_object = 0;
            }
            pc.add_column_value()?;
        }
        if pc.num_columns == 0 {
            pc.num_columns = pc.curr_list_object;
        }
        if pc.num_columns != pc.curr_list_object {
            return Err(self.partition_error(list.paren_pos, ER_PARTITION_COLUMN_LIST_ERROR, vec![]));
        }
        pc.curr_list_object = 0;
        Ok(())
    }
}

fn check_partition_name(name: &[u8]) -> Result<()> {
    match is_longer_than(name, NAME_CHAR_LEN) {
        true => Err(reported!(ER_TOO_LONG_IDENT, c_str(name))),
        false => Ok(()),
    }
}

/// Whether `itemize()` of this node alone leaves `LEX::safe_to_cache_query` set. A function that is neither native nor given
/// with its database is not known here.
fn is_safe_to_cache(e: &PtExpr) -> bool {
    const UNSAFE: [&str; 21] = [
        "AES_DECRYPT",
        "AES_ENCRYPT",
        "BENCHMARK",
        "CONNECTION_ID",
        "FOUND_ROWS",
        "GET_LOCK",
        "IS_FREE_LOCK",
        "IS_USED_LOCK",
        "LAST_INSERT_ID",
        "LOAD_FILE",
        "PS_CURRENT_THREAD_ID",
        "PS_THREAD_ID",
        "RAND",
        "RANDOM_BYTES",
        "RELEASE_ALL_LOCKS",
        "RELEASE_LOCK",
        "SLEEP",
        "SOURCE_POS_WAIT",
        "UUID",
        "UUID_SHORT",
        "WAIT_FOR_EXECUTED_GTID_SET",
    ];
    match &e.kind {
        PtExprKind::Func { class, .. } => !matches!(
            class,
            FuncClass::ItemFuncCurdateLocal
                | FuncClass::ItemFuncCurdateUtc
                | FuncClass::ItemFuncCurrentUser
                | FuncClass::ItemFuncUser
                | FuncClass::ItemFuncDatabase
                | FuncClass::ItemFuncRowCount
        ),
        PtExprKind::FuncDec { class, .. } => !matches!(
            class,
            FuncDecClass::PtiFunctionCallNonkeywordNow
                | FuncDecClass::PtiFunctionCallNonkeywordSysdate
                | FuncDecClass::ItemFuncCurtimeLocal
                | FuncDecClass::ItemFuncCurtimeUtc
                | FuncDecClass::ItemFuncNowUtc
        ),
        PtExprKind::UserVariable { .. }
        | PtExprKind::VariableAuxSetVar { .. }
        | PtExprKind::SpLocal { .. }
        | PtExprKind::FunctionCallGeneric2d { .. } => false,
        PtExprKind::FunctionCallGenericIdentSys {
            ident,
            opt_udf_expr_list: args,
        } => {
            let name = ident.to_ascii_uppercase();
            let is_geometry_from = name.starts_with(b"ST_")
                && [&b"FROMTEXT"[..], b"FROMTXT", b"FROMWKB"]
                    .iter()
                    .any(|end| name.ends_with(end));
            !(UNSAFE.iter().any(|unsafe_name| unsafe_name.as_bytes() == name)
                || name == b"UNIX_TIMESTAMP" && args.is_empty()
                || is_geometry_from && args.len() == 1)
        }
        _ => true,
    }
}
