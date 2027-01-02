// Copyright (c) 2013, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/parse_tree_nodes.h: the queries.

//! Queries: `SELECT` with everything in it but expressions.

use crate::error::Reported;
use crate::lex_string::LexString;
use crate::parse_location::{Pos, SymbolLocation};
use crate::parse_tree_column_attrs::PtType;
use crate::parse_tree_hints::PtHintList;
use crate::parse_tree_items::{Args, Expr, JsonOnResponse, PtExpr, PtExprKind, PtString};
use crate::parse_tree_node_base::Node;
use crate::parse_tree_window::PtWindow;
use crate::reported;
use crate::sp_head::SpNames;
use errors::ER_DERIVED_MUST_HAVE_ALIAS;
use strings::CharsetInfo;

/// `enum_order`
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum EnumOrder {
    NotRelevant,
    Asc,
    Desc,
}

/// `PT_order_expr`
#[derive(Clone, Debug)]
pub struct PtOrderExpr {
    pub pos: Pos,
    pub item: Expr,
    pub direction: EnumOrder,
}

/// `PT_order_list`, `PT_gorder_list`
#[derive(Clone, Debug)]
pub struct PtOrderList {
    pub pos: Pos,
    pub value: Vec<PtOrderExpr>,
}

/// `Table_ident`
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TableIdent {
    pub db: Option<LexString>,
    pub table: LexString,
}

/// `PT_select_stmt`. MySQL's `make_cmd()` calls `contextualize_safe` and refuses an `INTO` in the wrong place:
/// `PtQueryExpressionBody::has_into_clause` and `has_trailing_into_clause` are for that.
#[derive(Clone, Debug)]
pub struct PtSelectStmt {
    pub pos: Pos,
    /// `m_sql_command` is `SQLCOM_DO`: `DO a, b`.
    pub is_do: bool,
    pub qe: QueryExpressionBody,
    /// `INTO` at the end of the statement.
    pub into: Option<Box<PtIntoDestination>>,
    pub has_trailing_locking_clauses: bool,
}

/// `PT_query_expression_body *`
pub type QueryExpressionBody = Node<PtQueryExpressionBody>;

/// `PT_query_expression_body` and the classes made from it.
#[derive(Clone, Debug)]
pub struct PtQueryExpressionBody {
    /// Parentheses around it count.
    pub pos: Pos,
    pub kind: QueryExpressionBodyKind,
}

#[derive(Clone, Debug)]
pub enum QueryExpressionBodyKind {
    /// `PT_query_specification`: one `SELECT`.
    QuerySpecification(PtQuerySpecification),
    /// `PT_explicit_table`: `TABLE t`, as `SELECT * FROM t`.
    ExplicitTable(PtQuerySpecification),
    /// `PT_table_value_constructor`: `VALUES ROW(...), ...`
    TableValueConstructor(PtInsertValuesList),
    /// `PT_query_expression`: the whole of a query, at the top and in parentheses.
    QueryExpression(PtQueryExpression),
    /// `PT_set_operation`
    SetOperation(PtSetOperation),
    /// `PT_locking`: a query expression with `FOR UPDATE` and the like behind it.
    Locking {
        query_expression: QueryExpressionBody,
        locking_clauses: Vec<PtLockingClause>,
    },
}

/// `PT_query_specification`
#[derive(Clone, Debug)]
pub struct PtQuerySpecification {
    pub opt_hints: Option<Box<PtHintList>>,
    /// `Query_options::query_spec_options`: bits `SELECT_DISTINCT` and so on.
    pub options: u64,
    pub item_list: PtSelectItemList,
    /// `INTO` before `FROM`.
    pub opt_into1: Option<Box<PtIntoDestination>>,
    /// There is no `FROM`, not even `FROM DUAL`.
    pub is_from_clause_implicit: bool,
    pub from_clause: Vec<TableReference>,
    /// `PTI_where`
    pub opt_where_clause: Option<Expr>,
    pub opt_group_clause: Option<PtGroup>,
    /// `PTI_having`
    pub opt_having_clause: Option<Expr>,
    /// `PT_window_list`
    pub opt_window_clause: Vec<PtWindow>,
    /// `PTI_qualify`
    pub opt_qualify_clause: Option<Expr>,
}

// Options of a query, by their names and values in `sql/query_options.h`.
pub const SELECT_DISTINCT: u64 = 1 << 0;
pub const SELECT_STRAIGHT_JOIN: u64 = 1 << 1;
pub const SELECT_SMALL_RESULT: u64 = 1 << 3;
pub const SELECT_BIG_RESULT: u64 = 1 << 4;
pub const OPTION_FOUND_ROWS: u64 = 1 << 5;
pub const OPTION_BUFFER_RESULT: u64 = 1 << 17;
pub const SELECT_ALL: u64 = 1 << 24;
pub const SELECT_HIGH_PRIORITY: u64 = 1 << 34;

/// `PT_select_item_list`: `ExprWithAlias` or `Asterisk`.
#[derive(Clone, Debug)]
pub struct PtSelectItemList {
    pub pos: Pos,
    pub value: Vec<Expr>,
}

/// `PT_insert_values_list`: rows of values.
#[derive(Clone, Debug)]
pub struct PtInsertValuesList {
    pub pos: Pos,
    pub many_values: Vec<Args>,
}

/// `PT_query_expression`
#[derive(Clone, Debug)]
pub struct PtQueryExpression {
    pub with_clause: Option<Box<PtWithClause>>,
    pub body: QueryExpressionBody,
    /// `PT_order`
    pub order: Option<PtOrderList>,
    pub limit: Option<PtLimitClause>,
}

/// `Setop_type`
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SetopType {
    Union,
    Except,
    Intersect,
}

/// `PT_union`, `PT_except`, `PT_intersect`
#[derive(Clone, Debug)]
pub struct PtSetOperation {
    pub setop_type: SetopType,
    pub is_distinct: bool,
    /// Two or more: `flatten_equal_set_ops` has made one list of `a UNION b UNION c`.
    pub list: Vec<QueryExpressionBody>,
    pub is_rhs_in_parentheses: bool,
}

/// `PT_with_clause`
#[derive(Clone, Debug)]
pub struct PtWithClause {
    pub pos: Pos,
    pub list: Vec<PtCommonTableExpr>,
    pub recursive: bool,
}

/// `PT_common_table_expr`
#[derive(Clone, Debug)]
pub struct PtCommonTableExpr {
    pub pos: Pos,
    pub name: LexString,
    /// `m_subq_text`, `m_subq_text_offset`: the subquery, parentheses included, in the text without comments. MySQL parses it
    /// again for every reference but the first.
    pub subq_text: SymbolLocation,
    pub subq_node: Box<PtSubquery>,
    /// For parsing it again
    pub program: Option<Box<SpNames>>,
    /// Empty: none were given.
    pub column_names: Vec<LexString>,
}

/// `PT_subquery`
#[derive(Clone, Debug)]
pub struct PtSubquery {
    pub pos: Pos,
    pub qe: QueryExpressionBody,
}

/// `PT_limit_clause`, `Limit_options`
#[derive(Clone, Debug)]
pub struct PtLimitClause {
    pub pos: Pos,
    pub limit: Expr,
    pub opt_offset: Option<Expr>,
    /// `LIMIT offset, limit`
    pub is_offset_first: bool,
}

/// `olap_type`
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum OlapType {
    Unspecified,
    Rollup,
    Cube,
    GroupingSets,
}

/// `PT_group`
#[derive(Clone, Debug)]
pub struct PtGroup {
    pub pos: Pos,
    /// `group_list_vec`: one list, or one for every grouping set. `()` is a list of one `NULL`.
    pub group_list: Vec<PtOrderList>,
    pub olap: OlapType,
}

/// `Lock_strength`
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum LockStrength {
    Update,
    Share,
}

/// `Locked_row_action`
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum LockedRowAction {
    Wait,
    Skip,
    Nowait,
}

/// `PT_locking_clause`
#[derive(Clone, Debug)]
pub struct PtLockingClause {
    pub pos: Pos,
    pub lock_strength: LockStrength,
    pub locked_row_action: LockedRowAction,
    /// `None` is a `PT_query_block_locking_clause`, else a `PT_table_locking_clause` with the tables after `OF`.
    pub tables: Option<Vec<TableIdent>>,
}

// Tables.

/// `PT_table_reference *`
pub type TableReference = Node<PtTableReference>;

/// `PT_table_reference` and the classes made from it.
#[derive(Clone, Debug)]
pub struct PtTableReference {
    pub pos: Pos,
    pub kind: TableReferenceKind,
}

#[derive(Clone, Debug)]
pub enum TableReferenceKind {
    TableFactorTableIdent(PtTableFactorTableIdent),
    /// `PT_table_factor_function`: `JSON_TABLE(...)`
    TableFactorFunction(PtTableFactorFunction),
    /// `PT_table_reference_list_parens`: `(t1, t2)`
    TableReferenceListParens {
        table_list: Vec<TableReference>,
    },
    DerivedTable(PtDerivedTable),
    /// `PT_table_factor_joined_table`: a join in parentheses.
    TableFactorJoinedTable {
        joined_table: TableReference,
    },
    JoinedTable(PtJoinedTable),
}

/// `PT_table_factor_table_ident`
#[derive(Clone, Debug)]
pub struct PtTableFactorTableIdent {
    pub table_ident: TableIdent,
    pub opt_use_partition: Option<Vec<LexString>>,
    pub opt_table_alias: Option<LexString>,
    pub opt_key_definition: Option<Vec<IndexHint>>,
    pub opt_tablesample: Option<PtTablesample>,
}

/// `index_hint_type`
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum IndexHintType {
    Ignore,
    Use,
    Force,
}

// `index_clause_map`
pub const INDEX_HINT_MASK_JOIN: u8 = 1;
pub const INDEX_HINT_MASK_GROUP: u8 = 1 << 1;
pub const INDEX_HINT_MASK_ORDER: u8 = 1 << 2;
pub const INDEX_HINT_MASK_ALL: u8 = INDEX_HINT_MASK_JOIN | INDEX_HINT_MASK_GROUP | INDEX_HINT_MASK_ORDER;

/// `Index_hint`. Lists of them have MySQL's order: the last one of the text first.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IndexHint {
    pub hint_type: IndexHintType,
    pub clause: u8,
    /// `None`: `USE INDEX ()`.
    pub key_name: Option<LexString>,
}

/// `PT_tablesample`
#[derive(Clone, Debug)]
pub struct PtTablesample {
    pub pos: Pos,
    /// `BERNOULLI`, not `SYSTEM`
    pub bernoulli: bool,
    pub sample_percentage: Expr,
}

/// `PT_derived_table`
#[derive(Clone, Debug)]
pub struct PtDerivedTable {
    pub lateral: bool,
    pub subquery: Box<PtSubquery>,
    pub table_alias: LexString,
    /// Empty: none were given.
    pub column_names: Vec<LexString>,
}

// `PT_joined_table_type`: bits.
pub const JTT_INNER: u8 = 0x01;
pub const JTT_STRAIGHT: u8 = 0x02;
pub const JTT_NATURAL: u8 = 0x04;
pub const JTT_LEFT: u8 = 0x08;
pub const JTT_RIGHT: u8 = 0x10;
pub const JTT_STRAIGHT_INNER: u8 = JTT_STRAIGHT | JTT_INNER;
pub const JTT_NATURAL_INNER: u8 = JTT_NATURAL | JTT_INNER;
pub const JTT_NATURAL_LEFT: u8 = JTT_NATURAL | JTT_LEFT;
pub const JTT_NATURAL_RIGHT: u8 = JTT_NATURAL | JTT_RIGHT;

/// `PT_joined_table`
#[derive(Clone, Debug)]
pub struct PtJoinedTable {
    pub left: TableReference,
    pub join_pos: Pos,
    /// One of `JTT_INNER`, `JTT_STRAIGHT_INNER`, `JTT_NATURAL_*`, `JTT_LEFT`, `JTT_RIGHT`.
    pub join_type: u8,
    pub right: TableReference,
    pub condition: JoinCondition,
}

#[derive(Clone, Debug)]
pub enum JoinCondition {
    /// `PT_cross_join`
    None,
    /// `PT_joined_table_on`
    On(Expr),
    /// `PT_joined_table_using`
    Using(Vec<LexString>),
    /// `PT_joined_table_using` without a list.
    Natural,
}

/// `PT_table_factor_function`
#[derive(Clone, Debug)]
pub struct PtTableFactorFunction {
    pub expr: Expr,
    pub path: Expr,
    pub nested_columns: Vec<PtJsonTableColumn>,
    pub table_alias: LexString,
}

/// `PT_json_table_column`
#[derive(Clone, Debug)]
pub struct PtJsonTableColumn {
    pub pos: Pos,
    pub kind: JsonTableColumnKind,
}

#[derive(Clone, Debug)]
pub enum JsonTableColumnKind {
    /// `PT_json_table_column_for_ordinality`
    ForOrdinality { name: LexString },
    /// `PT_json_table_column_with_path`, `Json_table_column`
    WithPath(Box<PtJsonTableColumnWithPath>),
    /// `PT_json_table_column_with_nested_path`
    WithNestedPath {
        path: Expr,
        nested_columns: Vec<PtJsonTableColumn>,
    },
}

#[derive(Clone, Debug)]
pub struct PtJsonTableColumnWithPath {
    pub name: LexString,
    pub column_type: PtType,
    pub collation: Option<&'static CharsetInfo>,
    /// `JTC_EXISTS`, not `JTC_PATH`
    pub exists: bool,
    pub path: Expr,
    pub on_empty: JsonOnResponse,
    pub on_error: JsonOnResponse,
}

// INTO.

/// `PT_into_destination`
#[derive(Clone, Debug)]
pub struct PtIntoDestination {
    pub pos: Pos,
    pub kind: IntoDestinationKind,
}

#[derive(Clone, Debug)]
pub enum IntoDestinationKind {
    /// `PT_into_destination_outfile`
    Outfile(Box<PtIntoDestinationOutfile>),
    /// `PT_into_destination_dumpfile`; the name is in `character_set_filesystem`.
    Dumpfile { file_name: LexString },
    /// `PT_select_var_list`
    SelectVarList(Vec<PtSelectVar>),
}

/// `PT_select_var`: `@name`
#[derive(Clone, Debug)]
pub struct PtSelectVar {
    pub pos: Pos,
    pub name: LexString,
    /// `PT_select_sp_var`: a variable of the stored program, by its offset.
    pub sp_offset: Option<u32>,
}

/// Where a file of `INTO OUTFILE` goes.
#[derive(Clone, Debug)]
pub enum OutfileDestination {
    /// In `character_set_filesystem`.
    File(LexString),
    /// `URI_information`
    Uri(PtString),
    /// `WITH PARAMETERS '{...}'`
    Parameters(LexString),
}

/// `PT_into_destination_outfile`; a destination but a file is `OBJECT_STORE_DEST`.
#[derive(Clone, Debug)]
pub struct PtIntoDestinationOutfile {
    pub destination: OutfileDestination,
    pub file_info: FileInformation,
    pub field_term: FieldSeparators,
    pub line_term: LineSeparators,
}

/// `File_information`
#[derive(Clone, Debug, Default)]
pub struct FileInformation {
    pub filetype_str: Option<LexString>,
    pub compression: Option<LexString>,
    pub with_header: Option<bool>,
    pub cs: Option<&'static CharsetInfo>,
}

/// `Field_separators`
#[derive(Clone, Debug, Default)]
pub struct FieldSeparators {
    pub field_term: Option<PtString>,
    pub escaped: Option<PtString>,
    pub enclosed: Option<PtString>,
    pub opt_enclosed: bool,
    pub not_enclosed: bool,
    pub date_format: Option<PtString>,
    pub time_format: Option<PtString>,
    pub datetime_format: Option<PtString>,
    pub null_value: Option<PtString>,
    pub empty_value: Option<PtString>,
}

/// `Line_separators`
#[derive(Clone, Debug, Default)]
pub struct LineSeparators {
    pub line_term: Option<PtString>,
    pub line_start: Option<PtString>,
}

/// What `other` has wins.
pub(crate) fn set<T>(mine: &mut Option<T>, other: Option<T>) {
    if other.is_some() {
        *mine = other;
    }
}

impl FileInformation {
    /// `merge_file_information`: what `other` has wins.
    pub(crate) fn merge(&mut self, other: FileInformation) {
        set(&mut self.filetype_str, other.filetype_str);
        set(&mut self.compression, other.compression);
        set(&mut self.with_header, other.with_header);
        set(&mut self.cs, other.cs);
    }
}

impl FieldSeparators {
    /// `merge_field_separators`
    pub(crate) fn merge(&mut self, other: FieldSeparators) {
        set(&mut self.field_term, other.field_term);
        set(&mut self.escaped, other.escaped);
        set(&mut self.enclosed, other.enclosed);
        self.opt_enclosed |= other.opt_enclosed;
        self.not_enclosed |= other.not_enclosed;
        set(&mut self.date_format, other.date_format);
        set(&mut self.time_format, other.time_format);
        set(&mut self.datetime_format, other.datetime_format);
        set(&mut self.null_value, other.null_value);
        set(&mut self.empty_value, other.empty_value);
    }
}

impl LineSeparators {
    /// `merge_line_separators`
    pub(crate) fn merge(&mut self, other: LineSeparators) {
        set(&mut self.line_term, other.line_term);
        set(&mut self.line_start, other.line_start);
    }
}

impl PtOrderList {
    pub(crate) fn new(pos: Pos, first: PtOrderExpr) -> Box<PtOrderList> {
        Box::new(PtOrderList {
            pos,
            value: vec![first],
        })
    }

    pub(crate) fn push(mut self: Box<Self>, pos: Pos, next: PtOrderExpr) -> Box<PtOrderList> {
        self.pos = pos;
        self.value.push(next);
        self
    }
}

impl PtSelectStmt {
    /// It has an `INTO`, wherever it stands.
    pub fn has_into(&self) -> bool {
        self.into.is_some() || self.qe.has_into_clause()
    }
}

impl PtQueryExpressionBody {
    /// `is_set_operation`
    pub fn is_set_operation(&self) -> bool {
        match &self.kind {
            QueryExpressionBodyKind::SetOperation(_) => true,
            QueryExpressionBodyKind::QueryExpression(expression) => expression.body.is_set_operation(),
            QueryExpressionBodyKind::Locking { query_expression, .. } => query_expression.is_set_operation(),
            _ => false,
        }
    }

    /// `has_into_clause`: a query block in it has an `INTO`.
    pub fn has_into_clause(&self) -> bool {
        match &self.kind {
            QueryExpressionBodyKind::QuerySpecification(block) => block.opt_into1.is_some(),
            QueryExpressionBodyKind::ExplicitTable(_) | QueryExpressionBodyKind::TableValueConstructor(_) => false,
            QueryExpressionBodyKind::QueryExpression(expression) => expression.body.has_into_clause(),
            QueryExpressionBodyKind::SetOperation(operation) => operation.list.iter().any(|q| q.has_into_clause()),
            QueryExpressionBodyKind::Locking { query_expression, .. } => query_expression.has_into_clause(),
        }
    }

    /// `has_trailing_into_clause`: it ends with an `INTO`, as `SELECT 1 INTO @a`.
    pub fn has_trailing_into_clause(&self) -> bool {
        match &self.kind {
            QueryExpressionBodyKind::QuerySpecification(block) => {
                block.opt_into1.is_some()
                    && block.is_from_clause_implicit
                    && block.opt_where_clause.is_none()
                    && block.opt_group_clause.is_none()
                    && block.opt_having_clause.is_none()
                    && block.opt_window_clause.is_empty()
                    && block.opt_qualify_clause.is_none()
            }
            QueryExpressionBodyKind::QueryExpression(expression) => {
                expression.body.has_trailing_into_clause() && expression.order.is_none() && expression.limit.is_none()
            }
            QueryExpressionBodyKind::SetOperation(operation) => {
                !operation.is_rhs_in_parentheses && operation.list.last().unwrap().has_trailing_into_clause()
            }
            _ => false,
        }
    }

    /// `can_absorb_order_and_limit`: an `ORDER BY` and a `LIMIT` around it can become those of its only query block.
    pub fn can_absorb_order_and_limit(&self, order: bool, limit: bool) -> bool {
        match &self.kind {
            QueryExpressionBodyKind::QuerySpecification(_)
            | QueryExpressionBodyKind::ExplicitTable(_)
            | QueryExpressionBodyKind::TableValueConstructor(_) => true,
            QueryExpressionBodyKind::SetOperation(_) => false,
            QueryExpressionBodyKind::Locking { query_expression, .. } => {
                query_expression.can_absorb_order_and_limit(order, limit)
            }
            QueryExpressionBodyKind::QueryExpression(expression) => {
                !expression.body.is_set_operation()
                    && (expression.order.is_none() && expression.limit.is_none() || !order && limit)
            }
        }
    }

    /// `is_table_value_constructor`
    pub fn is_table_value_constructor(&self) -> bool {
        self.get_row_value_list().is_some()
    }

    /// `get_row_value_list`
    pub fn get_row_value_list(&self) -> Option<&PtInsertValuesList> {
        match &self.kind {
            QueryExpressionBodyKind::TableValueConstructor(rows) => Some(rows),
            QueryExpressionBodyKind::QueryExpression(expression) => expression.body.get_row_value_list(),
            QueryExpressionBodyKind::Locking { query_expression, .. } => query_expression.get_row_value_list(),
            _ => None,
        }
    }
}

pub(crate) fn query_expression_body(pos: Pos, kind: QueryExpressionBodyKind) -> QueryExpressionBody {
    Node::new(PtQueryExpressionBody { pos, kind })
}

/// `flatten_equal_set_ops`: `(a op b) op c` becomes one operation, if both are DISTINCT or both ALL.
pub(crate) fn flatten_equal_set_ops(
    pos: Pos,
    setop_type: SetopType,
    mut left: QueryExpressionBody,
    is_distinct: bool,
    right: QueryExpressionBody,
    is_right_in_parentheses: bool,
) -> QueryExpressionBody {
    match &mut left.kind {
        QueryExpressionBodyKind::SetOperation(operation)
            if operation.setop_type == setop_type && operation.is_distinct == is_distinct =>
        {
            operation.list.push(right);
            operation.is_rhs_in_parentheses = is_right_in_parentheses;
            left
        }
        _ => query_expression_body(
            pos,
            QueryExpressionBodyKind::SetOperation(PtSetOperation {
                setop_type,
                is_distinct,
                list: vec![left, right],
                is_rhs_in_parentheses: is_right_in_parentheses,
            }),
        ),
    }
}

/// The body of `TABLE t`.
pub(crate) fn explicit_table(pos: Pos, table: TableReference) -> QueryExpressionBody {
    let asterisk = PtExprKind::Asterisk {
        opt_schema_name: None,
        opt_table_name: None,
    };
    query_expression_body(
        pos,
        QueryExpressionBodyKind::ExplicitTable(PtQuerySpecification {
            opt_hints: None,
            options: 0,
            // Its position is empty, because no asterisk is in the text.
            item_list: PtSelectItemList {
                pos: Pos::default(),
                value: vec![Node::new(PtExpr {
                    pos: Pos::default(),
                    kind: asterisk,
                })],
            },
            opt_into1: None,
            is_from_clause_implicit: true,
            from_clause: vec![table],
            opt_where_clause: None,
            opt_group_clause: None,
            opt_having_clause: None,
            opt_window_clause: Vec::new(),
            opt_qualify_clause: None,
        }),
    )
}

pub(crate) fn joined_table(
    pos: Pos,
    left: TableReference,
    join_pos: Pos,
    join_type: u8,
    right: TableReference,
    condition: JoinCondition,
) -> TableReference {
    Node::new(PtTableReference {
        pos,
        kind: TableReferenceKind::JoinedTable(PtJoinedTable {
            left,
            join_pos,
            join_type,
            right,
            condition,
        }),
    })
}

/// `add_cross_join`: `left JOIN right`, where the join goes to the left end of the joins of `right`, so that
/// `a JOIN b JOIN c ON ...` is `(a JOIN b) JOIN c ON ...`.
pub(crate) fn add_cross_join(
    pos: Pos,
    left: TableReference,
    join_pos: Pos,
    join_type: u8,
    right: TableReference,
) -> TableReference {
    let mut root = right;
    let mut leaf = &mut root;
    while matches!(leaf.kind, TableReferenceKind::JoinedTable(_)) {
        let TableReferenceKind::JoinedTable(join) = &mut leaf.kind else {
            unreachable!()
        };
        leaf = &mut join.left;
    }
    // The leaf goes out for a moment, an empty list is in its place.
    let empty = Node::new(PtTableReference {
        pos,
        kind: TableReferenceKind::TableReferenceListParens { table_list: Vec::new() },
    });
    let right = std::mem::replace(leaf, empty);
    *leaf = joined_table(pos, left, join_pos, join_type, right, JoinCondition::None);
    root
}

/// `PT_query_expression`
pub(crate) fn query_expression(
    pos: Pos,
    with_clause: Option<Box<PtWithClause>>,
    body: QueryExpressionBody,
    order: Option<Box<PtOrderList>>,
    limit: Option<Box<PtLimitClause>>,
) -> QueryExpressionBody {
    query_expression_body(
        pos,
        QueryExpressionBodyKind::QueryExpression(PtQueryExpression {
            with_clause,
            body,
            order: order.map(|order| *order),
            limit: limit.map(|limit| *limit),
        }),
    )
}

/// `PT_locking`
pub(crate) fn locking(
    pos: Pos,
    query_expression: QueryExpressionBody,
    locking_clauses: Vec<PtLockingClause>,
) -> QueryExpressionBody {
    query_expression_body(
        pos,
        QueryExpressionBodyKind::Locking {
            query_expression,
            locking_clauses,
        },
    )
}

/// `DO a, b`
pub(crate) fn do_stmt(pos: Pos, item_list: PtSelectItemList) -> Box<PtSelectStmt> {
    let block = query_expression_body(
        pos,
        QueryExpressionBodyKind::QuerySpecification(PtQuerySpecification {
            opt_hints: None,
            options: 0,
            item_list,
            opt_into1: None,
            is_from_clause_implicit: true,
            from_clause: Vec::new(),
            opt_where_clause: None,
            opt_group_clause: None,
            opt_having_clause: None,
            opt_window_clause: Vec::new(),
            opt_qualify_clause: None,
        }),
    );
    Box::new(PtSelectStmt {
        pos,
        is_do: true,
        qe: query_expression(pos, None, block, None, None),
        into: None,
        has_trailing_locking_clauses: false,
    })
}

pub(crate) fn table_reference(pos: Pos, kind: TableReferenceKind) -> TableReference {
    Node::new(PtTableReference { pos, kind })
}

/// A table with nothing but its name.
pub(crate) fn table_factor(pos: Pos, table_ident: TableIdent) -> TableReference {
    table_reference(
        pos,
        TableReferenceKind::TableFactorTableIdent(PtTableFactorTableIdent {
            table_ident,
            opt_use_partition: None,
            opt_table_alias: None,
            opt_key_definition: None,
            opt_tablesample: None,
        }),
    )
}

/// `PT_derived_table`: its alias is optional only in the grammar.
pub(crate) fn derived_table(
    pos: Pos,
    lateral: bool,
    subquery: Box<PtSubquery>,
    table_alias: Option<LexString>,
    column_names: Vec<LexString>,
) -> Result<TableReference, Reported> {
    let table_alias = table_alias.ok_or_else(|| reported!(ER_DERIVED_MUST_HAVE_ALIAS))?;
    Ok(table_reference(
        pos,
        TableReferenceKind::DerivedTable(PtDerivedTable {
            lateral,
            subquery,
            table_alias,
            column_names,
        }),
    ))
}

pub(crate) fn into_outfile(
    pos: Pos,
    destination: OutfileDestination,
    file_info: FileInformation,
    field_term: FieldSeparators,
    line_term: LineSeparators,
) -> Box<PtIntoDestination> {
    Box::new(PtIntoDestination {
        pos,
        kind: IntoDestinationKind::Outfile(Box::new(PtIntoDestinationOutfile {
            destination,
            file_info,
            field_term,
            line_term,
        })),
    })
}
