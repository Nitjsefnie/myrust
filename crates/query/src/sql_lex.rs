// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/sql_lex.h, sql/table.h (Table_ref), sql/nested_join.h, sql/query_term.h, sql/item.h
// (Name_resolution_context).

//! The query blocks, query expressions and table references of a statement: MySQL's `LEX` with what hangs on it. Each kind lies in a
//! vector of its own and is named by its index, so that the resolver and the optimizer can change the graph in place.

use crate::iterators::Generation;
use crate::opt_hints::{GlobalHints, QbHintsId};
use crate::sql_base::MarkColumns;
use crate::table_function::TableFunctionJson;
use crate::{AccessPath, Join, MaterializeOperand, SemijoinMatOptimize, SubqueryEngine, ViewRef};
use handler::{MdlType, ThrLockType, ThrLockedRowAction};
use item::{CachedValue, ItemBase, ItemId, Items, QueryBlockId, QueryExpressionId, SlotId, TableId, TableMap};
use parser::{IndexHint, PtIntoDestination, PtSubquery, SpNames};
use session::Sqlcom;
use session::security_ctx::SecurityContext;
use std::collections::HashMap;
use std::ops::{Index, IndexMut};
use std::sync::Arc;

/// A `Name_resolution_context` of the statement.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ContextId(pub u32);

/// The statement, or a part that was parsed again
#[derive(Clone, Debug, Default)]
pub struct SourceText {
    pub text: Arc<[u8]>,
    pub param_positions: Vec<u32>,
    pub first_param: u32,
}

/// `Name_resolution_context`: where a column name is looked for.
#[derive(Clone, Debug, Default)]
pub struct NameResolutionContext {
    pub outer_context: Option<ContextId>,
    pub table_list: Option<TableId>,
    pub first_name_resolution_table: Option<TableId>,
    pub last_name_resolution_table: Option<TableId>,
    pub query_block: Option<QueryBlockId>,
    /// Errors in it are those of this view, whose columns must stay hidden.
    pub view_error_handler_arg: Option<TableId>,
    /// Of its definer, if it runs as that one.
    pub security_ctx: Option<Arc<SecurityContext>>,
    pub resolve_in_select_list: bool,
}

/// `enum_parsing_context`: the clause something stands in.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ParsingContext {
    #[default]
    None,
    Message,
    TopLevel,
    Join,
    SelectList,
    UpdateValue,
    InsertValues,
    InsertUpdate,
    Qep,
    Materialization,
    Duplicates,
    DuplicatesTmpTable,
    DuplicatesWeedout,
    Union,
    Intersect,
    Except,
    UnaryResult,
    Derived,
    Where,
    On,
    Window,
    GroupBy,
    Having,
    Qualify,
    OrderBy,
    Limit,
    OptimizedAway,
}

/// `Query_block::Resolve_place`
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ResolvePlace {
    #[default]
    None,
    JoinNest,
    Condition,
    Having,
    Qualify,
    SelectList,
}

/// `olap_type`
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum OlapType {
    #[default]
    Unspecified,
    Rollup,
    Cube,
    GroupingSets,
}

pub const UNCACHEABLE_DEPENDENT: u8 = 1;
pub const UNCACHEABLE_RAND: u8 = 2;
pub const UNCACHEABLE_SIDEEFFECT: u8 = 4;
/// Forces a function to be called once per row, as in a query that shows warnings.
pub const UNCACHEABLE_PREPARE: u8 = 16;
pub const UNCACHEABLE_UNITED: u8 = 32;

/// `enum_order`
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum OrderDirection {
    #[default]
    NotRelevant,
    Asc,
    Desc,
}

/// `ORDER`: one expression of ORDER BY, GROUP BY, PARTITION BY.
#[derive(Clone, Debug)]
pub struct Order {
    /// `item`: the place of the expression. At first one of its own, then that in `base_ref_items` if the select list has it.
    pub item: SlotId,
    /// `item_initial`
    pub item_initial: ItemId,
    pub direction: OrderDirection,
    /// It is an expression of the select list, by position or by name.
    pub in_field_list: bool,
    /// The alias it was written as.
    pub used_alias: Option<Arc<[u8]>>,
    /// `is_explicit`: the direction was written.
    pub is_explicit: bool,
    pub depend_map: TableMap,
    pub rollup_item: Option<ItemId>,
}

impl Order {
    pub fn new(items: &mut Items, item: ItemId, direction: OrderDirection) -> Order {
        Order {
            item: items.add_slot(item),
            item_initial: item,
            direction,
            in_field_list: false,
            used_alias: None,
            is_explicit: false,
            depend_map: 0,
            rollup_item: None,
        }
    }
}

/// `NESTED_JOIN`
#[derive(Clone, Debug, Default)]
pub struct NestedJoin {
    pub tables: Vec<TableId>,
    pub used_tables: TableMap,
    pub not_null_tables: TableMap,
    pub nj_map: u64,
    pub sj_depends_on: TableMap,
    pub sj_corr_tables: TableMap,
    pub query_block: Option<QueryBlockId>,
    pub sj_outer_exprs: Vec<ItemId>,
    pub sj_inner_exprs: Vec<ItemId>,
    pub sj_enabled_strategies: u64,
    pub sjm: SemijoinMatOptimize,
    pub nj_counter: u32,
    pub nj_total: u32,
    /// `query_block_id`
    pub query_block_number: u32,
    /// `first_nested`: the place in the plan of the first of its tables.
    pub first_nested: usize,
    pub natural_join_processed: bool,
}

/// A column of a join, by its place in `Lex::nj_columns`: several joins share it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct NjColumnId(pub u32);

/// `Natural_join_column`: a column of a NATURAL or USING join, and the table it comes from.
#[derive(Clone, Debug)]
pub struct NaturalJoinColumn {
    /// Its place in the `field_translation` of a view or merged derived table.
    pub view_field: Option<u32>,
    /// The item of a table's column, and the index of its field.
    pub table_field: Option<(ItemId, u16)>,
    pub name: Arc<[u8]>,
    pub table_ref: TableId,
    pub is_common: bool,
}

/// `Field_translator`: a column of a merged view or derived table.
#[derive(Clone, Debug)]
pub struct FieldTranslator {
    pub slot: SlotId,
    pub name: Arc<[u8]>,
}

/// `enum_view_algorithm` as it was decided.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ViewAlgorithm {
    #[default]
    Undefined,
    Temptable,
    Merge,
}

/// `Table_ref`: one mention of a table, view, derived table or join in a statement.
#[derive(Debug, Default)]
pub struct TableRef {
    pub sampling_percentage: Option<ItemId>,
    pub db: Arc<[u8]>,
    pub table_name: Arc<[u8]>,
    pub alias: Arc<[u8]>,
    pub is_alias: bool,
    /// The database was written.
    pub is_fqtn: bool,
    pub query_block: Option<QueryBlockId>,
    pub next_name_resolution_table: Option<TableId>,
    pub join_cond: Option<ItemId>,
    pub is_sj_or_aj_nest: bool,
    pub sj_inner_tables: TableMap,
    pub natural_join: Option<TableId>,
    pub is_natural_join: bool,
    pub join_using_fields: Option<Vec<Box<[u8]>>>,
    pub join_columns: Option<Vec<NjColumnId>>,
    pub is_join_columns_complete: bool,
    pub tableno: u32,
    pub map: TableMap,
    /// `derived`: the query a derived table, view or common table expression consists of.
    pub derived: Option<QueryExpressionId>,
    /// It had a query, which was merged.
    pub was_derived: bool,
    pub derived_column_names: Option<Vec<Box<[u8]>>>,
    pub is_view: bool,
    /// Set with `is_view`.
    pub view: Option<Box<ViewRef>>,
    /// `check_option`: the condition that a row written through the view has to fulfil, once `prepare_check_option` was called.
    pub check_option: Option<ItemId>,
    pub check_option_processed: bool,
    pub is_recursive_reference: bool,
    pub table_function: Option<Box<TableFunctionJson>>,
    pub field_translation: Option<Vec<FieldTranslator>>,
    /// `merge_underlying_list`: the tables of a merged query, in the order of `next_local`.
    pub merge_underlying_list: Vec<TableId>,
    pub belong_to_view: Option<TableId>,
    pub referencing_view: Option<TableId>,
    /// Of a table of a stored program, bit by `EnumEventType`.
    pub trg_event_map: u8,
    /// The foreign key whose other end the table is.
    pub open_for_fk_name: Option<Box<str>>,
    pub is_base_table: bool,
    pub derived_where_cond: Option<ItemId>,
    pub effective_algorithm: ViewAlgorithm,
    /// The inner table of an outer join.
    pub outer_join: bool,
    /// A RIGHT JOIN that was turned round.
    pub join_order_swapped: bool,
    pub straight: bool,
    pub updating: bool,
    pub updatable: bool,
    pub insertable: bool,
    pub updated: bool,
    pub inserted: bool,
    pub deleted: bool,
    pub dep_tables: TableMap,
    pub join_cond_dep_tables: TableMap,
    /// `TABLE::m_nullable`: it can be NULL-complemented.
    pub nullable: bool,
    /// `TABLE::covering_keys`, `merge_keys`, `keys_in_use_for_query`, `…_group_by`, `…_order_by`: bit by key number.
    pub covering_keys: u64,
    pub merge_keys: u64,
    pub keys_in_use_for_query: u64,
    pub keys_in_use_for_group_by: u64,
    pub keys_in_use_for_order_by: u64,
    pub force_index: bool,
    pub force_index_group: bool,
    pub force_index_order: bool,
    pub nested_join: Option<NestedJoin>,
    pub embedding: Option<TableId>,
    /// `join_list`: the nest it is in, or the top one of its query block.
    pub join_list: JoinList,
    pub internal_tmp_table: bool,
    /// It holds the rows of this set operation.
    pub set_operation: Option<QueryTermId>,
    pub optimized_away: bool,
    pub was_scalar_subquery: bool,
    /// `m_lock_descriptor`, `mdl_request.type`
    pub lock_type: ThrLockType,
    pub locked_row_action: ThrLockedRowAction,
    pub mdl_type: MdlType,
    pub index_hints: Vec<IndexHint>,
    /// `PARTITION (...)`
    pub partition_names: Option<Vec<Box<[u8]>>>,
    /// `m_common_table_expr`: a WITH clause of the statement, and its element.
    pub common_table_expr: Option<(u32, u32)>,
    pub grant: auth::GrantInfo,
    /// In a view: who reads the table
    pub security_ctx: Option<Arc<SecurityContext>>,
    pub opt_hints_qb: Option<QbHintsId>,
    /// `opt_hints_table`: the place in the hints of its query block.
    pub opt_hints_table: Option<u32>,
}

/// Which list of tables a `Table_ref` is in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JoinList {
    Block(QueryBlockId),
    Nest(TableId),
}

impl Default for JoinList {
    fn default() -> JoinList {
        JoinList::Block(QueryBlockId(0))
    }
}

impl TableRef {
    /// `no_keyread`: none for a table whose rows are changed
    pub fn keys_for_keyread(&self) -> u64 {
        match self.updated || self.deleted {
            true => 0,
            false => self.covering_keys,
        }
    }
    /// `algorithm`: what the view was made with.
    pub fn algorithm(&self) -> ViewAlgorithm {
        self.view.as_ref().map_or(ViewAlgorithm::Undefined, |v| v.algorithm)
    }
    pub fn is_view_or_derived(&self) -> bool {
        self.derived.is_some() || self.was_derived
    }
    pub fn is_derived(&self) -> bool {
        self.is_view_or_derived() && !self.is_view
    }
    /// Without `TABLE::pos_in_table_list`
    pub fn is_between_steps(&self) -> bool {
        self.internal_tmp_table && self.table_name.is_empty() && self.set_operation.is_none()
    }
    /// `is_internal`: nobody has granted anything on it.
    pub fn is_internal(&self) -> bool {
        self.is_derived()
            || self.table_function.is_some()
            || self.is_recursive_reference
            || self.common_table_expr.is_some()
            || self.internal_tmp_table
            || self.nested_join.is_some() && !self.is_view
    }

    pub fn is_base_table(&self) -> bool {
        !(self.is_view_or_derived() || self.table_function.is_some() || self.is_recursive_reference)
    }
    pub fn is_merged(&self) -> bool {
        self.effective_algorithm == ViewAlgorithm::Merge
    }
    pub fn uses_materialization(&self) -> bool {
        self.effective_algorithm == ViewAlgorithm::Temptable
    }
    pub fn is_sj_nest(&self) -> bool {
        self.is_sj_or_aj_nest && self.join_cond.is_none()
    }
    pub fn is_aj_nest(&self) -> bool {
        self.is_sj_or_aj_nest && self.join_cond.is_some()
    }
    pub fn set_tableno(&mut self, tableno: u32) {
        self.tableno = tableno;
        self.map = 1 << tableno;
    }
}

/// `Query_expression`: a query with its set operations, its ORDER BY and LIMIT.
#[derive(Clone, Debug, Default)]
pub struct QueryExpression {
    /// `master`
    pub outer_query_block: Option<QueryBlockId>,
    /// `slave` and its `next`.
    pub query_blocks: Vec<QueryBlockId>,
    pub query_term: Option<QueryTermId>,
    /// `item`: the subquery it is.
    pub item: Option<ItemId>,
    pub derived_table: Option<TableId>,
    pub first_recursive: Option<QueryBlockId>,
    pub m_lateral_deps: TableMap,
    pub explain_marker: ParsingContext,
    pub uncacheable: u8,
    pub prepared: bool,
    pub optimized: bool,
    pub executed: bool,
    pub select_limit_cnt: u64,
    pub offset_limit_cnt: u64,
    pub send_records: u64,
    pub reject_multiple_rows: bool,
    /// `Item_subselect::place`: the clause it stands in; and `m_subquery_used_tables`.
    pub place: ParsingContext,
    pub subquery_used_tables: TableMap,
    /// `m_with_clause`: the common table expressions it defines, by their place in `Lex::with_clauses`.
    pub with_clause: Option<u32>,
    pub root_access_path: Option<AccessPath>,
    /// `Item_subselect::indexsubquery_engine`
    pub engine: Option<Box<SubqueryEngine>>,
    /// `subselect_hash_sj_engine::root_access_path`
    pub materialized_path: Option<Box<AccessPath>>,
    /// `Query_result::estimated_rowcount`, `estimated_cost`
    pub estimated_rowcount: u64,
    pub estimated_cost: f64,
    /// `m_operands`: a set operation that writes into the table of who reads it.
    pub operands: Vec<MaterializeOperand>,
    /// `m_contains_except_all`
    pub contains_except_all: bool,
    /// How many rows its table has while it is recursive.
    pub stored_rows: Generation,
}

/// `PT_with_clause`: `WITH ...` once its query is being taken apart.
#[derive(Debug, Default)]
pub struct WithClause {
    pub recursive: bool,
    pub list: Vec<CommonTableExpr>,
    /// `m_most_inner_in_parsing`: the reference whose definition is being taken apart.
    pub most_inner_in_parsing: Option<TableId>,
}

/// `PT_common_table_expr`, `Common_table_expr`
#[derive(Debug, Default)]
pub struct CommonTableExpr {
    pub name: Box<[u8]>,
    /// Empty: none were given.
    pub column_names: Vec<Box<[u8]>>,
    /// `m_subq_text`: every reference but the first parses it again.
    pub subq_text: Box<[u8]>,
    pub program: Option<Box<SpNames>>,
    /// The number of parameters of the statement before it.
    pub first_param: u32,
    /// Of `subq_node`
    pub source: SourceText,
    /// `None` once the first reference has taken it.
    pub subq_node: Option<Box<PtSubquery>>,
    pub references: Vec<TableId>,
    pub recursive: bool,
    /// `tmp_tables`: the references that have a table of their own, all on the same rows.
    pub tmp_tables: Vec<TableId>,
}

/// `Window`: a window as the statement defines or names it.
#[derive(Debug, Default)]
pub struct Window {
    pub name: Option<Box<[u8]>>,
    pub partition_by: Vec<Order>,
    pub order_by: Vec<Order>,
    pub frame: Option<WindowFrame>,
    /// `m_inherit_from`: the name in `OVER (w ...)`.
    pub inherit_from: Option<Box<[u8]>>,
    /// `OVER w`
    pub is_reference: bool,
    /// It is the last one that is computed.
    pub is_last: bool,
    pub functions: Vec<ItemId>,
    /// The window that `inherit_from` names.
    pub ancestor: Option<u32>,
    /// References to the expressions.
    pub partition_items: Vec<ItemId>,
    pub order_by_items: Vec<ItemId>,
    /// Empty: its rows need no sort.
    pub sorting_order: Vec<Order>,
    /// Of both ends of a RANGE frame.
    pub comparators: [Vec<WindowComparator>; 2],
    pub needs_buffering: bool,
    pub definition_position: Option<u32>,
}

/// Compares a row with the end of a frame; `cache` has the value of the current row.
#[derive(Clone, Copy, Debug)]
pub struct WindowComparator {
    pub cache: ItemId,
    pub less: ItemId,
    pub greater: ItemId,
}

/// `PT_frame`
#[derive(Debug)]
pub struct WindowFrame {
    pub unit: parser::WindowFrameUnit,
    pub from: WindowBorder,
    pub to: WindowBorder,
    pub originally_absent: bool,
    pub exclusion: Option<parser::WindowFrameExclusion>,
}

/// `PT_border`
#[derive(Debug)]
pub struct WindowBorder {
    pub border_type: parser::WindowBorderType,
    pub value: Option<ItemId>,
    pub int_type: Option<mysys::my_time::IntervalType>,
}

/// A node of the tree of set operations.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct QueryTermId(pub u32);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QueryTermType {
    QueryBlock,
    Unary,
    Intersect,
    Except,
    Union,
}

/// `Query_term` and its subclasses.
#[derive(Clone, Debug)]
pub struct QueryTerm {
    pub term_type: QueryTermType,
    /// The query block itself, or the one that does the ORDER BY and LIMIT of a set operation.
    pub query_block: QueryBlockId,
    pub parent: Option<QueryTermId>,
    pub children: Vec<QueryTermId>,
    /// `m_last_distinct`, `m_first_distinct`: up to this child duplicates are removed, from this one on they are.
    pub last_distinct: usize,
    pub first_distinct: usize,
    pub is_materialized: bool,
    /// `m_types`: the types of its columns, one `TypeHolder` for each.
    pub types: Vec<ItemId>,
    pub result_table: Option<TableId>,
}

impl QueryTerm {
    /// The leaf of a query without set operations.
    pub fn block(query_block: QueryBlockId) -> QueryTerm {
        QueryTerm {
            term_type: QueryTermType::QueryBlock,
            query_block,
            parent: None,
            children: Vec::new(),
            last_distinct: 0,
            first_distinct: 0,
            is_materialized: false,
            types: Vec::new(),
            result_table: None,
        }
    }
}

/// `Query_block`: one SELECT.
#[derive(Debug, Default)]
pub struct QueryBlock {
    pub master: Option<QueryExpressionId>,
    /// `slave` and its `next`: the subqueries and derived tables in it.
    pub inner_query_expressions: Vec<QueryExpressionId>,
    pub select_number: u32,
    pub nest_level: i32,
    pub context: Option<ContextId>,
    pub first_context: Vec<ContextId>,
    pub db: Option<Box<[u8]>>,

    /// The select list, then hidden items (ORDER BY, GROUP BY) in front of it: `Items::base(item).hidden`.
    pub fields: Vec<ItemId>,
    /// Places in `Items` in a row: the visible items of the select list, then the hidden ones in the order they were added.
    pub base_ref_items: Vec<SlotId>,
    /// How many of the select list are resolved: a reference to a later one is an error.
    pub resolved_fields: usize,
    pub with_wild: u32,
    pub n_sum_items: usize,
    pub n_child_sum_items: usize,
    pub n_scalar_subqueries: usize,
    pub select_n_where_fields: usize,
    pub select_n_having_items: usize,
    pub added_non_hidden_fields: usize,
    pub row_value_list: Option<Vec<Vec<ItemId>>>,
    pub is_table_value_constructor: bool,
    /// The places its columns read from, one for each: they hold the items of the current row (`Item_values_column::set_value`).
    pub values_slots: Vec<SlotId>,

    /// `m_table_list` in the order of `next_local`.
    pub table_list: Vec<TableId>,
    /// `m_table_nest`
    pub table_nest: Vec<TableId>,
    pub sj_nests: Vec<TableId>,
    pub leaf_tables: Vec<TableId>,
    pub embedding: Option<TableId>,
    pub end_lateral_table: Option<TableId>,
    pub resolve_nest: Option<TableId>,

    pub where_cond: Option<ItemId>,
    pub having_cond: Option<ItemId>,
    pub qualify_cond: Option<ItemId>,
    pub group_list: Vec<Order>,
    pub order_list: Vec<Order>,
    pub select_limit: Option<ItemId>,
    pub offset_limit: Option<ItemId>,
    /// Both together, once their values are known.
    pub limit_with_offset: u64,
    pub m_limit_1: bool,
    pub m_use_select_limit: bool,
    pub m_internal_limit: bool,
    pub windows: Vec<u32>,
    pub ftfunc_list: Vec<ItemId>,
    pub olap: OlapType,
    /// `rollup_group_items`, `rollup_sums`
    pub rollup_items: Vec<ItemId>,

    /// `m_base_options`, `m_active_options`: `SELECT_…`, `OPTION_…`.
    pub base_options: u64,
    pub active_options: u64,

    /// `inner_sum_func_list`: aggregates of this block that stand in subqueries.
    pub inner_sum_func_list: Vec<ItemId>,
    pub sj_candidates: Option<Vec<ItemId>>,
    /// Those of which WHERE or ON is an AND.
    pub and_top_subqueries: Vec<ItemId>,

    pub m_agg_func_used: bool,
    pub with_sum_func: bool,
    pub having_fix_field: bool,
    pub group_fix_field: bool,
    pub window_order_fix_field: bool,
    pub is_item_list_lookup: bool,
    pub subquery_in_having: bool,
    pub resolve_place: ResolvePlace,
    pub parsing_place: ParsingContext,
    pub in_sum_expr: u32,
    pub in_window_expr: u32,
    pub current_order_by_number: i32,

    pub hidden_group_field_count: usize,
    pub hidden_order_field_count: usize,
    pub derived_table_count: u32,
    pub table_func_count: u32,
    pub materialized_derived_table_count: u32,
    pub partitioned_table_count: u32,
    pub cond_count: u32,
    pub between_count: u32,
    pub max_equal_elems: u32,
    pub outer_join: TableMap,
    pub select_list_tables: TableMap,
    pub original_tables_map: TableMap,
    pub uncacheable: u8,
    pub m_right_joins: bool,
    pub m_empty_query: bool,
    pub allow_merge_derived: bool,
    pub exclude_from_table_unique_test: bool,
    pub no_table_names_allowed: bool,
    pub was_implicitly_grouped: bool,
    pub skip_local_transforms: bool,
    /// `linkage == GLOBAL_OPTIONS_TYPE`: it only orders and limits a set operation.
    pub is_global_options: bool,
    /// `m_current_table_nest`: the nest that tables of FROM are being added to; `None` is `table_nest`.
    pub current_table_nest: Option<TableId>,
    /// `recursive_reference`: the table in FROM that is the common table expression this block belongs to.
    pub recursive_reference: Option<TableId>,
    pub n_stored_func_calls: usize,
    pub number_of_grouping_sets: u32,
    pub opt_hints_qb: Option<QbHintsId>,
    /// Once it is optimized.
    pub join: Option<Box<Join>>,
}

impl QueryBlock {
    pub fn is_explicitly_grouped(&self) -> bool {
        !self.group_list.is_empty()
    }
    pub fn is_implicitly_grouped(&self) -> bool {
        self.m_agg_func_used && self.group_list.is_empty()
    }
    pub fn is_grouped(&self) -> bool {
        self.m_agg_func_used || !self.group_list.is_empty()
    }
    pub fn is_non_primitive_grouped(&self) -> bool {
        self.olap != OlapType::Unspecified
    }
    pub fn is_distinct(&self) -> bool {
        self.active_options & session::query_options::SELECT_DISTINCT != 0
    }
    pub fn is_ordered(&self) -> bool {
        !self.order_list.is_empty()
    }
    pub fn has_limit(&self) -> bool {
        self.select_limit.is_some()
    }
    pub fn has_tables(&self) -> bool {
        !self.table_list.is_empty()
    }
    pub fn can_skip_distinct(&self) -> bool {
        self.is_grouped() && self.hidden_group_field_count == 0 && self.olap == OlapType::Unspecified
    }
    pub fn all_tables_map(&self) -> TableMap {
        (1 << self.leaf_tables.len()) - 1
    }
    pub fn add_base_options(&mut self, options: u64) {
        self.base_options |= options;
        self.active_options |= options;
    }
    pub fn remove_base_options(&mut self, options: u64) {
        self.base_options &= !options;
        self.active_options &= !options;
    }
    /// `make_active_options`
    pub fn make_active_options(&mut self, session: u64, added: u64, removed: u64) {
        self.active_options = (self.base_options | added | session) & !removed;
    }
    /// `source_table_is_one_row`
    pub fn source_table_is_one_row(&self) -> bool {
        self.table_list.is_empty()
            && (!self.is_table_value_constructor || self.row_value_list.as_ref().is_some_and(|r| r.len() == 1))
    }
}

/// What tables in FROM are locked with: `Yacc_state::m_lock_type`, `m_mdl_type`
#[derive(Clone, Copy, Debug)]
pub struct YaccLocks {
    pub lock_type: ThrLockType,
    pub mdl_type: MdlType,
}

impl Default for YaccLocks {
    fn default() -> Self {
        YaccLocks {
            lock_type: ThrLockType::ReadDefault,
            mdl_type: MdlType::SharedRead,
        }
    }
}

/// `LEX`, as far as it describes queries. The items and the open tables lie beside it (`Statement`), so that an item can be resolved while
/// the names are looked up here.
#[derive(Debug, Default)]
pub struct Lex {
    pub query_blocks: Vec<QueryBlock>,
    pub query_expressions: Vec<QueryExpression>,
    pub query_terms: Vec<QueryTerm>,
    pub table_refs: Vec<TableRef>,
    pub contexts: Vec<NameResolutionContext>,
    pub nj_columns: Vec<NaturalJoinColumn>,
    /// `unit`
    pub unit: Option<QueryExpressionId>,
    /// `query_tables`: every table of the statement in the order of `next_global`.
    pub query_tables: Vec<TableId>,
    pub current_query_block: Option<QueryBlockId>,
    /// One bit for each nesting level at which an aggregate may stand now.
    pub allow_sum_func: u64,
    pub deny_window_func: u64,
    /// `Item_sum::save_deny_window_func` of the aggregates being resolved.
    pub saved_deny_window_func: Vec<u64>,
    /// The aggregate being resolved.
    pub in_sum_func: Option<ItemId>,
    pub insert_table: Option<TableId>,
    /// `insert_table_leaf`: the base table that INSERT writes, itself or below a view.
    pub insert_table_leaf: Option<TableId>,
    /// `in_update_value_clause`: the values of ON DUPLICATE KEY UPDATE are being resolved.
    pub in_update_value_clause: bool,
    /// `use_only_table_context`: names are only looked for in the tables given.
    pub use_only_table_context: bool,
    /// `THD::where`: the clause being resolved, for messages.
    pub where_: &'static str,
    /// `THD::want_privilege`
    pub want_privilege: u64,
    /// Columns of a new view: some privilege on each will do
    pub any_privileges: Vec<(ItemId, u64)>,
    /// For the table that INSERT and its like write
    pub insert_privilege: u64,
    pub is_local_load: bool,
    /// `THD::mark_used_columns`
    pub mark_used_columns: MarkColumns,
    /// `context_analysis_only`: a view, stored program or derived table is only looked at.
    pub context_analysis_only: u8,
    /// `THD::derived_tables_processing`: the query being resolved is one in FROM, whose columns are marked when they are used.
    pub derived_tables_processing: bool,
    pub ignore: bool,
    pub is_explain: bool,
    /// `explain_format->is_iterator_based`
    pub explains_iterators: bool,
    pub is_explain_analyze: bool,
    /// Of its hint, in milliseconds
    pub max_execution_time: Option<u64>,
    /// `opt_hints_global` of the statement and of each view in it
    pub opt_hints: Vec<GlobalHints>,
    /// That of the text being taken apart
    pub own_hints: Option<u32>,
    /// The first query block of this text
    pub hint_first_block: u32,
    pub expressions_of_gc_items: HashMap<ItemId, ItemId>,
    /// What EXPLAIN prints for columns of constant tables.
    pub const_values: HashMap<(TableId, u16), Option<Vec<u8>>>,
    pub safe_to_cache_query: bool,
    pub sql_command: Sqlcom,
    /// `context_stack`: the contexts names of the statement text belong to, the current one last.
    pub context_stack: Vec<Option<ContextId>>,
    /// `select_number`: how many query blocks were numbered.
    pub select_number: u32,
    pub with_clauses: Vec<WithClause>,
    pub windows: Vec<Window>,
    /// `param_list`: the item of each `?`.
    pub param_list: Vec<ItemId>,
    /// The values of an execution, by the number of the `?`.
    pub param_values: Vec<ParamValue>,
    /// Where each `?` stands in the raw text (`pos_in_query`).
    pub param_positions: Vec<u32>,
    /// Where the variables of the stored program stand in the text
    pub sp_variable_uses: Vec<SpVariableUse>,
    /// `reparse_common_table_expr_at`: the number of the first `?` of the text being taken apart.
    pub first_param: u32,
    /// `reparse_common_table_expr_count`, `reparse_common_table_expr_bytes`
    pub cte_reparses: (u32, usize),
    /// `result`: where `SELECT ... INTO` sends its rows.
    pub result: Option<Box<PtIntoDestination>>,
    /// `binlog_stmt_flags`: why it cannot be logged as a statement, `BINLOG_STMT_UNSAFE_…` as bits.
    pub binlog_stmt_flags: u32,
    /// `set_var_list`: the `a` of each `@a := x`
    pub set_var_list: Vec<Box<[u8]>>,
    pub parsing_options: ParsingOptions,
    /// `THD::parsing_system_view`: it may call the functions that are not for users.
    pub parsing_system_view: bool,
    pub parsing_view: Option<TableId>,
    /// `keep_diagnostics == DA_KEEP_COUNTS`: it reads `@@warning_count`, so the last statement's conditions stay.
    pub keep_diagnostics: bool,
    /// The text `Pos::cpp` counts in.
    pub text: Arc<[u8]>,
    pub yacc_locks: YaccLocks,
    /// The clause that no engine here computes
    pub only_in_secondary_engine: Option<&'static str>,
    /// UPDATE and DELETE: rows that are put aside keep the positions of the tables' rows (`tables_to_get_rowid_for`).
    pub needs_row_ids: bool,
    /// `sroutines`: the stored programs that the statement calls itself, each once.
    pub sroutines: Vec<Sroutine>,
    pub data_change: Option<Box<DataChange>>,
    /// `duplicates`
    pub on_duplicate_update: bool,
    pub replaces: bool,
}

/// What EXPLAIN prints of a change of rows.
#[derive(Clone, Debug, Default)]
pub struct DataChange {
    pub insert_field_list: Vec<ItemId>,
    pub insert_many_values: Vec<Vec<ItemId>>,
    pub update_field_list: Vec<ItemId>,
    pub update_value_list: Vec<ItemId>,
}

#[derive(Clone, Debug)]
pub struct SpVariableUse {
    pub start: u32,
    pub end: u32,
    pub offset: u32,
    pub name: Box<[u8]>,
    /// `limit_clause_param`
    pub is_limit: bool,
}

/// What EXECUTE gives a parameter.
#[derive(Clone, Debug)]
pub struct ParamValue {
    pub value: CachedValue,
    pub unsigned: bool,
    /// The type that the parameter got when the statement was prepared, if the value fits it.
    pub derived: Option<Box<ItemBase>>,
}

impl ParamValue {
    pub fn null() -> ParamValue {
        ParamValue {
            value: CachedValue::Null,
            unsigned: false,
            derived: None,
        }
    }
}

/// `Sroutine_hash_entry`
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Sroutine {
    pub routine_type: RoutineType,
    pub db: Box<[u8]>,
    pub name: Box<[u8]>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RoutineType {
    Function,
    Procedure,
}

/// `st_parsing_options`: what may stand in the statement; a view allows less.
#[derive(Clone, Copy, Debug)]
pub struct ParsingOptions {
    pub allows_variable: bool,
    pub allows_select_into: bool,
    pub allows_subquery: bool,
}

impl Default for ParsingOptions {
    fn default() -> ParsingOptions {
        ParsingOptions {
            allows_variable: true,
            allows_select_into: true,
            allows_subquery: true,
        }
    }
}

// `enum_binlog_stmt_unsafe`, by its place.
pub const BINLOG_STMT_UNSAFE_LIMIT: u32 = 1 << 0;
pub const BINLOG_STMT_UNSAFE_SYSTEM_TABLE: u32 = 1 << 1;
pub const BINLOG_STMT_UNSAFE_AUTOINC_COLUMNS: u32 = 1 << 2;
pub const BINLOG_STMT_UNSAFE_UDF: u32 = 1 << 3;
pub const BINLOG_STMT_UNSAFE_SYSTEM_VARIABLE: u32 = 1 << 4;
pub const BINLOG_STMT_UNSAFE_SYSTEM_FUNCTION: u32 = 1 << 5;
pub const BINLOG_STMT_UNSAFE_SKIP_LOCKED: u32 = 1 << 20;
pub const BINLOG_STMT_UNSAFE_NOWAIT: u32 = 1 << 21;

pub const CONTEXT_ANALYSIS_ONLY_PREPARE: u8 = 1;
pub const CONTEXT_ANALYSIS_ONLY_VIEW: u8 = 2;
pub const CONTEXT_ANALYSIS_ONLY_DERIVED: u8 = 4;

macro_rules! indexed {
    ($($id:ty => $field:ident: $value:ty),* $(,)?) => {$(
        impl Index<$id> for Lex {
            type Output = $value;
            #[inline]
            fn index(&self, id: $id) -> &$value {
                &self.$field[id.0 as usize]
            }
        }
        impl IndexMut<$id> for Lex {
            #[inline]
            fn index_mut(&mut self, id: $id) -> &mut $value {
                &mut self.$field[id.0 as usize]
            }
        }
    )*};
}
indexed! {
    QueryBlockId => query_blocks: QueryBlock,
    QueryExpressionId => query_expressions: QueryExpression,
    QueryTermId => query_terms: QueryTerm,
    TableId => table_refs: TableRef,
    ContextId => contexts: NameResolutionContext,
    NjColumnId => nj_columns: NaturalJoinColumn,
}

impl Lex {
    /// The text of the statement is kept or shown.
    pub fn need_correct_ident(&self) -> bool {
        self.explains_iterators
            || self.is_view_context_analysis()
            || matches!(
                self.sql_command,
                Sqlcom::CreateView | Sqlcom::ShowCreate | Sqlcom::ShowTables
            )
    }

    /// `table_or_sp_used`
    pub fn table_or_sp_used(&self) -> bool {
        !self.query_tables.is_empty() || !self.sroutines.is_empty()
    }

    /// `sp_add_used_routine`
    pub fn add_sroutine(&mut self, routine_type: RoutineType, db: &[u8], name: &[u8]) {
        let routine = Sroutine {
            routine_type,
            db: db.into(),
            name: name.into(),
        };
        if !self.sroutines.contains(&routine) {
            self.sroutines.push(routine);
        }
    }

    pub fn add_context(&mut self, context: NameResolutionContext) -> ContextId {
        self.contexts.push(context);
        ContextId(self.contexts.len() as u32 - 1)
    }

    pub fn is_view_context_analysis(&self) -> bool {
        self.context_analysis_only & CONTEXT_ANALYSIS_ONLY_VIEW != 0
    }

    pub fn current(&self) -> QueryBlockId {
        self.current_query_block.expect("a query block is being resolved")
    }

    /// `Query_block::outer_query_block`
    pub fn outer_query_block(&self, block: QueryBlockId) -> Option<QueryBlockId> {
        self[self[block].master?].outer_query_block
    }

    /// `Query_expression::is_simple`: no set operation.
    pub fn is_simple(&self, expression: QueryExpressionId) -> bool {
        let term = self[expression].query_term.expect("the query expression is complete");
        self[term].term_type == QueryTermType::QueryBlock
    }

    /// `Query_expression::global_parameters`: the block with the ORDER BY and LIMIT of the whole.
    pub fn global_parameters(&self, expression: QueryExpressionId) -> QueryBlockId {
        self[self[expression].query_term.expect("the query expression is complete")].query_block
    }

    /// `Table_ref::is_inner_table_of_outer_join`
    pub fn is_inner_table_of_outer_join(&self, table: TableId) -> bool {
        let mut nest = Some(table);
        while let Some(t) = nest {
            if self[t].outer_join {
                return true;
            }
            nest = self[t].embedding;
        }
        false
    }

    /// `clear_correlated_query_blocks`: the tables of derived tables in it whose rows depend on the row around them.
    pub fn correlated_tables(&self, expression: QueryExpressionId) -> Vec<TableId> {
        let depends = |&t: &TableId| {
            let query = self[t].derived.filter(|_| self[t].uses_materialization());
            query.is_some_and(|q| self[q].uncacheable & UNCACHEABLE_DEPENDENT != 0)
        };
        let blocks = self[expression].query_blocks.iter();
        blocks
            .flat_map(|&b| self[b].leaf_tables.iter().copied().filter(depends))
            .collect()
    }

    /// `LEX::push_context`, `pop_context`, `current_context`
    pub fn push_context(&mut self, context: Option<ContextId>) {
        self.context_stack.push(context);
    }
    pub fn pop_context(&mut self) {
        self.context_stack.pop();
    }
    pub fn current_context(&self) -> Option<ContextId> {
        self.context_stack.last().copied().flatten()
    }

    /// `LEX::set_uncacheable`: `block` and those around it are executed again each time, for this reason.
    pub fn set_uncacheable(&mut self, block: QueryBlockId, cause: u8) {
        self.safe_to_cache_query = false;
        let mut next = Some(block);
        while let Some(b) = next {
            let expression = self[b].master.expect("it is part of a query");
            if Some(expression) == self.unit {
                break;
            }
            self[b].uncacheable |= cause;
            self[expression].uncacheable |= cause;
            next = self.outer_query_block(b);
        }
    }

    /// `Table_ref::top_table`: the view of the statement that the table belongs to, or itself.
    pub fn top_table(&self, table: TableId) -> TableId {
        let mut top = table;
        while let Some(view) = self[top].belong_to_view.filter(|&view| view != top) {
            top = view;
        }
        top
    }

    /// `resolve_in_table_list_only`
    pub fn resolve_in_table_list_only(&mut self, context: ContextId, tables: Option<TableId>) {
        let c = &mut self[context];
        c.table_list = tables;
        c.first_name_resolution_table = tables;
        c.resolve_in_select_list = false;
    }

    /// `LEX::deny_window_function`
    pub fn deny_window_function(&self, block: QueryBlockId) -> bool {
        let level = self[self.current()].nest_level;
        block != self.current() || (!self.allow_sum_func | self.deny_window_func) >> level & 1 != 0
    }
}
