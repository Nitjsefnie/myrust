// Copyright (c) 2011, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/opt_explain_format.h, sql/opt_explain_traditional.cc.

//! What EXPLAIN has to say about a table or a clause, and the traditional form of it: one row for each.

use crate::SortClause;
use crate::opt_explain_json::ExplainFormatJson;
use item::QueryExpressionId;

/// `enum_parsing_context` as the formats use it: what the rows that come now are part of.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Ctx {
    Join,
    OrderBy,
    GroupBy,
    Distinct,
    BufferResult,
    QepTab,
    Materialization,
    DuplicatesWeedout,
    SelectList,
    UpdateValue,
    InsertValues,
    InsertUpdate,
    Derived,
    OptimizedAwaySubquery,
    Where,
    Having,
    Qualify,
    OrderBySq,
    GroupBySq,
    Union,
    Intersect,
    Except,
    Unary,
    UnionResult,
    IntersectResult,
    ExceptResult,
    UnaryResult,
    QuerySpec,
    Message,
    Window,
}

/// `Extra_tag`
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExtraTag {
    UsingTemporary,
    UsingFilesort,
    UsingIndexCondition,
    Using,
    RangeCheckedForEachRecord,
    UsingWhere,
    NotExists,
    UsingMrr,
    UsingIndex,
    FullScanOnNullKey,
    UsingIndexForGroupBy,
    UsingIndexForSkipScan,
    Distinct,
    LooseScan,
    StartTemporary,
    EndTemporary,
    FirstMatch,
    UsingJoinBuffer,
    ConstRowNotFound,
    UniqueRowNotFound,
    ImpossibleOnCondition,
    FtHints,
    BackwardScan,
    Recursive,
    TableFunction,
    SkipRecordsInRange,
    Rematerialize,
}

impl ExtraTag {
    /// `traditional_extra_tags`, `json_extra_tags`
    pub(crate) fn names(self) -> (&'static str, &'static str) {
        use ExtraTag::*;
        match self {
            UsingTemporary => ("Using temporary", "using_temporary_table"),
            UsingFilesort => ("Using filesort", "using_filesort"),
            UsingIndexCondition => ("Using index condition", "index_condition"),
            Using => ("Using", ""),
            RangeCheckedForEachRecord => ("Range checked for each record", "range_checked_for_each_record"),
            UsingWhere => ("Using where", "using_where"),
            NotExists => ("Not exists", "not_exists"),
            UsingMrr => ("Using MRR", "using_MRR"),
            UsingIndex => ("Using index", "using_index"),
            FullScanOnNullKey => ("Full scan on NULL key", "full_scan_on_NULL_key"),
            UsingIndexForGroupBy => ("Using index for group-by", "using_index_for_group_by"),
            UsingIndexForSkipScan => ("Using index for skip scan", "using_index_for_skip_scan"),
            Distinct => ("Distinct", "distinct"),
            LooseScan => ("LooseScan", "loosescan"),
            StartTemporary => ("Start temporary", ""),
            EndTemporary => ("End temporary", ""),
            FirstMatch => ("FirstMatch", "first_match"),
            UsingJoinBuffer => ("Using join buffer", "using_join_buffer"),
            ConstRowNotFound => ("const row not found", "const_row_not_found"),
            UniqueRowNotFound => ("unique row not found", "unique_row_not_found"),
            ImpossibleOnCondition => ("Impossible ON condition", "impossible_on_condition"),
            FtHints => ("Ft_hints:", "ft_hints"),
            BackwardScan => ("Backward index scan", "backward_index_scan"),
            Recursive => ("Recursive", "recursive"),
            TableFunction => ("Table function:", "table_function"),
            SkipRecordsInRange => ("Index dive skipped due to FORCE", "skip_records_in_range_due_to_force"),
            Rematerialize => ("Rematerialize", "rematerialize"),
        }
    }
}

/// `enum_mod_type`
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ModType {
    #[default]
    None,
    Insert,
    Update,
    Delete,
    Replace,
}

/// A window as FORMAT=JSON tells of it.
#[derive(Clone, Debug, Default)]
pub struct ExplainWindow {
    pub name: String,
    /// `None`: the optimizer made it.
    pub definition_position: Option<u32>,
    pub is_last: bool,
    pub uses_tmp_table: bool,
    pub filesort_key: Vec<String>,
    /// It has a buffer of rows, and whether its frames are computed from the one before.
    pub frame_buffer: Option<bool>,
    pub functions: Vec<String>,
}

/// `qep_row`
#[derive(Clone, Debug, Default)]
pub struct QepRow {
    pub id: Option<u32>,
    pub select_type: &'static str,
    /// That of the statement itself: a change of rows is named instead.
    pub is_top: bool,
    pub table_name: Option<String>,
    pub partitions: Vec<String>,
    pub join_type: Option<&'static str>,
    pub possible_keys: Vec<String>,
    pub key: Option<String>,
    pub key_len: Option<String>,
    pub key_parts: Vec<String>,
    pub reference: Vec<String>,
    pub rows: Option<u64>,
    pub prefix_rows: Option<u64>,
    pub filtered: Option<f32>,
    pub extra: Vec<(ExtraTag, Option<String>)>,
    pub message: Option<&'static str>,
    pub attached_condition: Option<String>,
    pub read_cost: Option<f64>,
    pub prefix_cost: Option<f64>,
    pub cond_cost: Option<f64>,
    pub data_size_query: Option<String>,
    pub used_columns: Vec<String>,
    pub partial_update_columns: Vec<String>,
    pub query_block_id: u32,
    pub is_dependent: bool,
    pub is_uncacheable: bool,
    pub using_temporary: bool,
    pub mod_type: ModType,
    pub is_materialized_from_subquery: bool,
    pub derived_clone_id: u32,
    pub windows: Vec<ExplainWindow>,
}

impl QepRow {
    /// `push_select_type`
    pub fn select_type_text(&self) -> String {
        let prefix = match () {
            () if self.is_dependent => "DEPENDENT ",
            () if self.is_uncacheable => "UNCACHEABLE ",
            () => "",
        };
        let name = match self.mod_type {
            _ if !self.is_top => self.select_type,
            ModType::None => self.select_type,
            ModType::Insert => "INSERT",
            ModType::Update => "UPDATE",
            ModType::Delete => "DELETE",
            ModType::Replace => "REPLACE",
        };
        format!("{prefix}{name}")
    }

    /// The column Extra.
    pub fn extra_text(&self) -> Option<String> {
        if self.extra.is_empty() {
            return self.message.map(str::to_string);
        }
        use ExtraTag::*;
        let parts = self.extra.iter().map(|(tag, data)| {
            let name = tag.names().0;
            match (data, tag) {
                (None, _) => name.to_string(),
                (Some(data), FirstMatch) => format!("{name}({data})"),
                (Some(data), RangeCheckedForEachRecord | UsingIndexForGroupBy | UsingJoinBuffer | Rematerialize) => {
                    format!("{name} ({data})")
                }
                (Some(data), _) => format!("{name} {data}"),
            }
        });
        Some(parts.collect::<Vec<_>>().join("; "))
    }
}

/// `Explain_format_flags`: of each clause, whether it is there, sorts, and uses a temporary table. MySQL's `ESP_IS_SIMPLE` is never set there.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct SortFlags {
    pub exists: bool,
    pub using_filesort: bool,
    pub using_tmptable: bool,
}

/// `Explain_format`
pub(crate) enum ExplainFormat {
    Traditional { row: Box<QepRow>, rows: Vec<QepRow> },
    Json(Box<ExplainFormatJson>),
}

impl ExplainFormat {
    pub fn is_hierarchical(&self) -> bool {
        matches!(self, ExplainFormat::Json(_))
    }

    pub fn begin_context(&mut self, ctx: Ctx, subquery: Option<QueryExpressionId>, flags: SortFlags) {
        if let ExplainFormat::Json(json) = self {
            json.begin_context(ctx, subquery, flags);
        }
    }

    pub fn end_context(&mut self, ctx: Ctx) {
        if let ExplainFormat::Json(json) = self {
            json.end_context(ctx);
        }
    }

    pub fn flush_entry(&mut self) {
        if let ExplainFormat::Traditional { row, rows } = self {
            rows.push(*std::mem::take(row));
        }
    }

    /// The context that is open now, for `entry_of`.
    pub fn current(&self) -> usize {
        match self {
            ExplainFormat::Traditional { .. } => 0,
            ExplainFormat::Json(json) => json.current,
        }
    }

    pub fn entry_of(&mut self, context: usize) -> &mut QepRow {
        match self {
            ExplainFormat::Traditional { row, .. } => row,
            ExplainFormat::Json(json) => json.entry_of(context),
        }
    }

    pub fn entry(&mut self) -> &mut QepRow {
        match self {
            ExplainFormat::Traditional { row, .. } => row,
            ExplainFormat::Json(json) => json.entry(),
        }
    }
}

/// The context that a clause opens.
pub(crate) fn context_of(clause: SortClause) -> Ctx {
    match clause {
        SortClause::OrderBy => Ctx::OrderBy,
        SortClause::GroupBy => Ctx::GroupBy,
        SortClause::Distinct => Ctx::Distinct,
        SortClause::BufferResult => Ctx::BufferResult,
        SortClause::Windowing => Ctx::Window,
    }
}
