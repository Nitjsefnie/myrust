// Copyright (c) 2013, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/parse_tree_nodes.cc, sql/parse_tree_window.cc, sql/parse_tree_node_base.cc, sql/query_term.cc
// (pushdown_limit_order_by), and of sql/sql_lex.cc and sql/sql_parse.cc what builds query blocks and lists of tables.

//! `contextualize()`: makes the query blocks, tables and conditions of a [`Lex`] from the parse tree. The order in which the parts are looked at
//! is MySQL's, since the first error counts.

use crate::Resolver;
use crate::sql_base::is_infoschema_db;
use crate::sql_lex::*;
use errors::*;
use handler::{MdlType, ThrLockType, ThrLockedRowAction, mdl_type_for_dml};
use item::*;
use parser::{
    JoinCondition, LexString, LockStrength, LockedRowAction, PtBorder, PtDerivedTable, PtGroup, PtHint, PtHintList,
    PtInsertValuesList, PtIntoDestination, PtJoinedTable, PtLimitClause, PtLockingClause, PtOrderList,
    PtQueryExpression, PtQueryExpressionBody, PtQuerySpecification, PtSelectStmt, PtSetOperation, PtSubquery,
    PtTableFactorTableIdent, PtTableReference, PtWindow, PtWithClause, QueryExpressionBody, QueryExpressionBodyKind,
    SetopType, TableIdent, TableReference, TableReferenceKind,
};
use session::query_options::*;
use session::{GLOBAL, Reported, STACK_MIN_SIZE, Severity, Sqlcom};
use strings::my_charset_utf8mb3_general_ci as system_charset_info;

const MAX_SELECT_NESTING: i32 = 62;
/// `NAME_LEN`, `NAME_CHAR_LEN`
const NAME_LEN: usize = 64 * 3;
const NAME_CHAR_LEN: usize = 64;

/// `Surrounding_context`
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SurroundingContext {
    Top,
    QuerySpecification,
    TableValueConstructor,
    QueryExpression,
    Subquery,
    SetOperation(SetopType, bool),
}

/// `QueryLevel`
struct QueryLevel {
    context: SurroundingContext,
    elts: Vec<QueryTermId>,
    has_order: bool,
}

/// `Parse_context`: the query block the nodes belong to, and what stands around it.
pub struct ParseContext {
    pub select: QueryBlockId,
    stack: Vec<QueryLevel>,
}

impl ParseContext {
    pub fn new(select: QueryBlockId) -> ParseContext {
        let mut pc = ParseContext {
            select,
            stack: Vec::new(),
        };
        pc.push(SurroundingContext::Top, false);
        pc
    }

    fn push(&mut self, context: SurroundingContext, has_order: bool) {
        self.stack.push(QueryLevel {
            context,
            elts: Vec::new(),
            has_order,
        });
    }

    fn top(&mut self) -> &mut QueryLevel {
        self.stack
            .last_mut()
            .expect("the outermost level is never popped before the end")
    }

    /// `is_top_level_union_all`
    fn is_top_level_union_all(&self, setop_type: SetopType) -> bool {
        use SurroundingContext::*;
        if setop_type != SetopType::Union {
            return false;
        }
        for level in self.stack.iter().rev() {
            match level.context {
                SetOperation(SetopType::Union, false) => {}
                SetOperation(..) | Subquery => return false,
                QueryExpression if level.has_order => return false,
                _ => {}
            }
        }
        true
    }
}

fn boxed(s: &LexString) -> Box<[u8]> {
    s.as_bytes().into()
}

impl Lex {
    /// `LEX::new_empty_query_block`
    fn new_empty_query_block(&mut self) -> QueryBlockId {
        self.query_blocks.push(QueryBlock::default());
        QueryBlockId(self.query_blocks.len() as u32 - 1)
    }

    /// `Query_block::set_context`
    fn set_context(&mut self, block: QueryBlockId, outer_context: Option<ContextId>) {
        let context = self.add_context(NameResolutionContext {
            query_block: Some(block),
            outer_context,
            resolve_in_select_list: true,
            ..Default::default()
        });
        self[block].context = Some(context);
        self.push_context(Some(context));
    }

    pub(crate) fn add_query_term(&mut self, term: QueryTerm) -> QueryTermId {
        self.query_terms.push(term);
        QueryTermId(self.query_terms.len() as u32 - 1)
    }

    /// `Query_term_unary(term)`. Its block is made by the query expression around it; until then it has that of `term`.
    fn new_unary(&mut self, child: QueryTermId) -> QueryTermId {
        let mut term = QueryTerm::block(self[child].query_block);
        term.term_type = QueryTermType::Unary;
        term.children.push(child);
        self.add_query_term(term)
    }

    /// `Query_expression::query_terms`, children first.
    pub fn query_terms(&self, term: QueryTermId, f: &mut dyn FnMut(QueryTermId)) {
        for &child in &self[term].children {
            self.query_terms(child, f);
        }
        f(term);
    }

    /// `Query_block::renumber`
    fn renumber(&mut self, block: QueryBlockId) {
        self.select_number += 1;
        self[block].select_number = self.select_number;
        self[block].nest_level = self.outer_query_block(block).map_or(0, |b| self[b].nest_level + 1);
        for expression in self[block].inner_query_expressions.clone() {
            self.renumber_selects(expression);
        }
    }

    /// `Query_expression::renumber_selects`
    fn renumber_selects(&mut self, expression: QueryExpressionId) {
        let mut blocks = Vec::new();
        if let Some(term) = self[expression].query_term {
            self.query_terms(term, &mut |t| blocks.push(self[t].query_block));
        }
        for block in blocks {
            self.renumber(block);
        }
    }

    /// `Query_expression::include_down`
    pub(crate) fn include_down(&mut self, expression: QueryExpressionId, outer: QueryBlockId) {
        self[outer].inner_query_expressions.insert(0, expression);
        self[expression].outer_query_block = Some(outer);
        self.renumber_selects(expression);
    }

    /// `Query_expression::create_post_processing_block`
    fn create_post_processing_block(&mut self, expression: QueryExpressionId, is_unary: bool) -> QueryBlockId {
        let first = self[expression].query_blocks[0];
        let block = self.new_empty_query_block();
        self[block].master = Some(expression);
        self[block].nest_level = self[first].nest_level;
        self[block].select_number = i32::MAX as u32;
        self[block].is_global_options = true;
        let outer = self[self[first].context.expect("every block has one")].outer_context;
        self.set_context(block, outer);
        self[block].no_table_names_allowed = !is_unary || self[first].is_ordered() || self[first].has_limit();
        self.pop_context();
        block
    }

    /// The nest that tables of FROM are being added to.
    fn current_nest(&mut self, block: QueryBlockId) -> &mut Vec<TableId> {
        match self[block].current_table_nest {
            Some(nest) => &mut self[nest].nested_join.as_mut().expect("a nest").tables,
            None => &mut self[block].table_nest,
        }
    }

    fn join_list(&self, block: QueryBlockId) -> JoinList {
        match self[block].current_table_nest {
            Some(nest) => JoinList::Nest(nest),
            None => JoinList::Block(block),
        }
    }

    pub fn add_table_ref(&mut self, table: TableRef) -> TableId {
        self.table_refs.push(table);
        TableId(self.table_refs.len() as u32 - 1)
    }

    /// `Table_ref::new_nested_join`
    pub(crate) fn new_nested_join(&mut self, block: QueryBlockId, alias: &str) -> TableId {
        let table = TableRef {
            alias: alias.as_bytes().into(),
            query_block: Some(block),
            embedding: self[block].embedding,
            join_list: self.join_list(block),
            nested_join: Some(NestedJoin::default()),
            ..Default::default()
        };
        self.add_table_ref(table)
    }

    /// `Query_block::init_nested_join`
    fn init_nested_join(&mut self, block: QueryBlockId) {
        let nest = self.new_nested_join(block, "(nested_join)");
        self.current_nest(block).insert(0, nest);
        self[block].embedding = Some(nest);
        self[block].current_table_nest = Some(nest);
    }

    /// `Query_block::end_nested_join`
    fn end_nested_join(&mut self, block: QueryBlockId) {
        let nest = self[block].embedding.expect("init_nested_join ran");
        let embedding = self[nest].embedding;
        self[block].embedding = embedding;
        self[block].current_table_nest = match self[nest].join_list {
            JoinList::Nest(outer) => Some(outer),
            JoinList::Block(_) => None,
        };
        if let [embedded] = self[nest].nested_join.as_ref().expect("a nest").tables[..] {
            let join_list = self[nest].join_list;
            self[embedded].join_list = join_list;
            self[embedded].embedding = embedding;
            self.current_nest(block)[0] = embedded;
        }
    }

    /// `Query_block::nest_last_join`: the last `count` tables become one.
    fn nest_last_join(&mut self, block: QueryBlockId, count: usize) -> TableId {
        let nest = self.new_nested_join(block, "(nest_last_join)");
        let tables: Vec<TableId> = self.current_nest(block).drain(..count).collect();
        for &table in &tables {
            self[table].join_list = JoinList::Nest(nest);
            self[table].embedding = Some(nest);
            if self[table].natural_join.is_some() {
                self[nest].is_natural_join = true;
            }
        }
        self[nest].nested_join.as_mut().expect("just made").tables = tables;
        self.current_nest(block).insert(0, nest);
        nest
    }

    /// `Query_block::add_joined_table`
    pub fn add_joined_table(&mut self, block: QueryBlockId, table: TableId) {
        self.current_nest(block).insert(0, table);
        self[table].join_list = self.join_list(block);
        self[table].embedding = self[block].embedding;
    }

    /// `Query_block::set_lock_for_table`
    pub fn set_lock_for_table(&mut self, table: TableId, lock_type: ThrLockType, action: ThrLockedRowAction) {
        let t = &mut self[table];
        t.lock_type = lock_type;
        t.locked_row_action = action;
        t.updating = lock_type >= ThrLockType::ReadNoInsert;
        t.mdl_type = mdl_type_for_dml(lock_type);
    }
}

/// `Ident_name_check`
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IdentNameCheck {
    Ok,
    Wrong,
    TooLong,
}

/// `check_table_name`
pub fn check_table_name(name: &[u8]) -> IdentNameCheck {
    let cs = system_charset_info;
    if name.is_empty() || name.len() > NAME_LEN {
        return IdentNameCheck::Wrong;
    }
    let (mut at, mut length, mut last_char_is_space) = (0, 0, false);
    while at < name.len() {
        last_char_is_space = cs.isspace(name[at]);
        at += cs.ismbchar(&name[at..]).max(1);
        length += 1;
    }
    if last_char_is_space {
        IdentNameCheck::Wrong
    } else if length > NAME_CHAR_LEN {
        IdentNameCheck::TooLong
    } else {
        IdentNameCheck::Ok
    }
}

/// `check_column_name`: `true` if it is no name for a column.
pub fn check_column_name(name: &[u8]) -> bool {
    name.is_empty() || name.contains(&0) || {
        let checked = check_table_name(name);
        checked != IdentNameCheck::Ok && (name.len() <= NAME_LEN || system_charset_info.numchars(name) > NAME_CHAR_LEN)
    }
}

impl Resolver<'_> {
    /// `check_and_convert_db_name`
    pub fn check_and_convert_db_name(&mut self, db: &[u8]) -> Result<Box<[u8]>, Reported> {
        let mut name = db.to_vec();
        if GLOBAL.lower_case_table_names.get() != 0 {
            system_charset_info.casedn_str(&mut name);
        }
        match check_table_name(&name) {
            IdentNameCheck::Ok => Ok(name.into()),
            IdentNameCheck::Wrong => Err(self.thd.my_error(ER_WRONG_DB_NAME, &[db.into()])),
            IdentNameCheck::TooLong => Err(self.thd.my_error(ER_TOO_LONG_IDENT, &[db.into()])),
        }
    }

    /// `LEX::create_query_expr_and_block`, `new_query`
    pub fn new_query(&mut self, current: Option<QueryBlockId>) -> Result<QueryBlockId, Reported> {
        let outer_context = self.lex.current_context();
        let place = current.map_or(ParsingContext::None, |b| self.lex[b].parsing_place);
        if current.is_some_and(|b| self.lex[b].nest_level >= MAX_SELECT_NESTING) {
            return Err(self.thd.my_error(ER_TOO_HIGH_LEVEL_OF_NESTING_FOR_SELECT, &[]));
        }
        let lex = &mut *self.lex;
        lex.query_expressions.push(QueryExpression {
            explain_marker: place,
            place,
            ..Default::default()
        });
        let expression = QueryExpressionId(lex.query_expressions.len() as u32 - 1);
        if let Some(outer) = current {
            lex.include_down(expression, outer);
        }
        let block = lex.new_empty_query_block();
        lex[block].master = Some(expression);
        lex[expression].query_blocks.push(block);
        lex.select_number += 1;
        lex[block].select_number = lex.select_number;
        lex[block].nest_level = current.map_or(0, |b| lex[b].nest_level + 1);
        let term = lex.add_query_term(QueryTerm::block(block));
        lex[expression].query_term = Some(term);
        let is_visible = place != ParsingContext::None
            && !(place == ParsingContext::InsertUpdate
                && !lex.is_simple(
                    lex[current.expect("it has a place")]
                        .master
                        .expect("it is part of a query"),
                ));
        lex.set_context(block, outer_context.filter(|_| is_visible));
        Ok(block)
    }

    /// `LEX::new_top_level_query`
    pub fn new_top_level_query(&mut self) -> Result<QueryBlockId, Reported> {
        let block = self.new_query(None)?;
        self.lex.unit = self.lex[block].master;
        self.lex.current_query_block = Some(block);
        self.lex.where_ = crate::sql_resolver::DEFAULT_WHERE;
        self.make_params()?;
        Ok(block)
    }

    /// `LEX::new_set_operation_query`
    fn new_set_operation_query(&mut self, current: QueryBlockId) -> Result<QueryBlockId, Reported> {
        let expression = self.lex[current].master.expect("it is part of a query");
        if Some(expression) == self.lex.unit && self.lex.result.is_some() {
            return Err(self.thd.my_error(ER_MISPLACED_INTO, &[]));
        }
        let lex = &mut *self.lex;
        let block = lex.new_empty_query_block();
        let place = lex[expression].query_blocks.iter().position(|&b| b == current);
        let place = place.map_or(lex[expression].query_blocks.len(), |i| i + 1);
        lex[expression].query_blocks.insert(place, block);
        lex[block].master = Some(expression);
        lex.select_number += 1;
        lex[block].select_number = lex.select_number;
        lex[block].nest_level = lex[current].nest_level;
        let first = lex[expression].query_blocks[0];
        let outer = lex[lex[first].context.expect("every block has one")].outer_context;
        lex.set_context(block, outer);
        Ok(block)
    }

    /// `Parse_context::finalize_query_expression`
    pub fn finalize_query_expression(&mut self, pc: &mut ParseContext) -> Result<(), Reported> {
        let level = pc.stack.pop().expect("the outermost level");
        let [top] = level.elts[..] else {
            unreachable!("one query stands at the top");
        };
        let top = self.pushdown_limit_order_by(top, None)?;
        let expression = self.lex[pc.select].master.expect("it is part of a query");
        self.lex[expression].query_term = Some(top);
        self.validate_structure(top, 0)?;
        pc.select = self.lex[expression].query_blocks[0];
        Ok(())
    }

    /// `Query_term::validate_structure`
    fn validate_structure(&mut self, term: QueryTermId, level: i32) -> Result<(), Reported> {
        if level > MAX_SELECT_NESTING {
            return Err(self.thd.my_error(ER_TOO_HIGH_LEVEL_OF_NESTING_FOR_SELECT, &[]));
        }
        if self.lex[term].term_type == QueryTermType::QueryBlock {
            return Ok(());
        }
        for child in self.lex[term].children.clone() {
            self.validate_structure(child, level + 1)?;
        }
        self.lex.renumber(self.lex[term].query_block);
        Ok(())
    }

    /// `Query_term::pushdown_limit_order_by`: parentheses that change nothing go, and their ORDER BY and LIMIT into what they hold.
    fn pushdown_limit_order_by(
        &mut self,
        term: QueryTermId,
        parent: Option<QueryTermId>,
    ) -> Result<QueryTermId, Reported> {
        self.lex[term].parent = parent;
        match self.lex[term].term_type {
            QueryTermType::QueryBlock => {}
            QueryTermType::Unary => {
                let this_block = self.lex[term].query_block;
                let child = self.lex[term].children[0];
                let child_block = self.lex[child].query_block;
                if !self.lex[this_block].is_ordered() && self.absorb_limit_of(child_block, this_block)? {
                    return self.pushdown_limit_order_by(child, parent);
                }
                if !self.lex[child_block].is_ordered() && !self.lex[child_block].has_limit() {
                    self.lex[child_block].order_list = std::mem::take(&mut self.lex[this_block].order_list);
                    self.absorb_limit_of(child_block, this_block)?;
                    self.move_block_contents(this_block, child_block);
                    return self.pushdown_limit_order_by(child, parent);
                }
                self.lex[term].children[0] = self.pushdown_limit_order_by(child, Some(term))?;
            }
            _ => {
                for i in 0..self.lex[term].children.len() {
                    let child = self.lex[term].children[i];
                    self.lex[term].children[i] = self.pushdown_limit_order_by(child, Some(term))?;
                }
            }
        }
        Ok(term)
    }

    /// What `from`, a block around `to`, held besides ORDER BY and LIMIT belongs to `to` now.
    fn move_block_contents(&mut self, from: QueryBlockId, to: QueryBlockId) {
        let windows = std::mem::take(&mut self.lex[from].windows);
        self.lex[to].windows.splice(0..0, windows);
        let f = &self.lex[from];
        let counts = [
            f.select_n_where_fields,
            f.n_sum_items,
            f.n_child_sum_items,
            f.n_scalar_subqueries,
            f.n_stored_func_calls,
            f.select_n_having_items,
        ];
        let t = &mut self.lex[to];
        t.select_n_where_fields += counts[0];
        t.n_sum_items += counts[1];
        t.n_child_sum_items += counts[2];
        t.n_scalar_subqueries += counts[3];
        t.n_stored_func_calls += counts[4];
        t.select_n_having_items += counts[5];
        let context = t.context.expect("every block has one");
        // `Item::change_context_processor`
        for order in self.lex[to].order_list.clone() {
            let mut names = Vec::new();
            self.items.walk(order.item_initial, Walk::Postfix, &mut |_, id| {
                names.push(id);
                false
            });
            for id in names {
                match &mut self.items[id].kind {
                    ItemKind::Field(f) => f.ident.context = context.0,
                    ItemKind::Ref(r) => r.ident.context = context.0,
                    _ => {}
                }
            }
        }
        for expression in std::mem::take(&mut self.lex[from].inner_query_expressions) {
            self.lex.include_down(expression, to);
            let inner = self.lex[expression].query_blocks[0];
            let outer = self.lex[self.lex[inner].context.expect("every block has one")].outer_context;
            if let Some(outer) = outer {
                self.lex[outer].query_block = Some(to);
            }
        }
    }

    /// `Query_block::absorb_limit_of`: `false` if both have a limit and one is not known.
    fn absorb_limit_of(&mut self, block: QueryBlockId, parent: QueryBlockId) -> Result<bool, Reported> {
        let (limit, offset) = (self.lex[parent].select_limit, self.lex[parent].offset_limit);
        let Some(own) = self.lex[block].select_limit else {
            self.lex[block].select_limit = limit;
            self.lex[block].offset_limit = offset;
            return Ok(true);
        };
        let Some(outer) = limit else { return Ok(true) };
        let constant = |r: &Self, id: ItemId| matches!(r.items[id].kind, ItemKind::Literal(_));
        if !constant(self, own) || !constant(self, outer) {
            return Ok(false);
        }
        if self.limit_value(outer)? < self.limit_value(own)? {
            self.lex[block].select_limit = limit;
        }
        self.lex[block].offset_limit = match (self.lex[block].offset_limit, offset) {
            (None, offset) => offset,
            (own, None) => own,
            (Some(a), Some(b)) => {
                let sum = self.limit_value(a)?.wrapping_add(self.limit_value(b)?);
                Some(self.items.add(Item::int(sum, true, 21)))
            }
        };
        Ok(true)
    }

    fn limit_value(&mut self, id: ItemId) -> Result<i64, Reported> {
        Ok(self.items_context().eval().val_int(id)?.unwrap_or(0))
    }

    // Statements and query expressions.

    /// `PT_select_stmt::make_cmd`: the whole of SELECT and DO. The statement's first block is made already.
    pub fn contextualize_select(&mut self, statement: PtSelectStmt) -> Result<(), Reported> {
        self.lex.sql_command = if statement.is_do { Sqlcom::Do } else { Sqlcom::Select };
        let mut pc = ParseContext::new(self.lex.current());
        let has_trailing_into = statement.qe.has_trailing_into_clause();
        self.contextualize_query(&mut pc, statement.qe)?;
        let has_inner_into = self.lex.result.is_some();
        if has_inner_into && statement.into.is_some() {
            return Err(self.thd.my_error(ER_MULTIPLE_INTO_CLAUSES, &[]));
        }
        let has_into = statement.into.is_some();
        if let Some(into) = statement.into {
            self.contextualize_into(&mut pc, into)?;
        }
        self.finalize_query_expression(&mut pc)?;
        let is_set_operation = !self.lex.is_simple(self.lex.unit.expect("a query"));
        if has_into && statement.has_trailing_locking_clauses
            || has_inner_into && is_set_operation && (!has_trailing_into || statement.has_trailing_locking_clauses)
        {
            self.thd
                .push_warning(Severity::Warning, ER_WARN_DEPRECATED_INNER_INTO, &[]);
        }
        Ok(())
    }

    /// `PT_query_expression_body::contextualize`
    pub fn contextualize_query(&mut self, pc: &mut ParseContext, body: QueryExpressionBody) -> Result<(), Reported> {
        self.thd.check_stack_overrun(STACK_MIN_SIZE)?;
        let PtQueryExpressionBody { kind, .. } = body.into_inner();
        match kind {
            QueryExpressionBodyKind::QuerySpecification(block) | QueryExpressionBodyKind::ExplicitTable(block) => {
                self.contextualize_query_specification(pc, block)
            }
            QueryExpressionBodyKind::TableValueConstructor(rows) => {
                pc.push(SurroundingContext::TableValueConstructor, false);
                let rows = self.contextualize_values(pc, rows)?;
                let block = &mut self.lex[pc.select];
                block.is_table_value_constructor = true;
                block.fields.extend(rows.first().into_iter().flatten());
                block.row_value_list = Some(rows);
                self.end_of_block(pc);
                Ok(())
            }
            QueryExpressionBodyKind::QueryExpression(expression) => self.contextualize_query_expression(pc, expression),
            QueryExpressionBodyKind::SetOperation(operation) => self.contextualize_setop(pc, operation),
            QueryExpressionBodyKind::Locking {
                query_expression,
                locking_clauses,
            } => {
                self.contextualize_query(pc, query_expression)?;
                locking_clauses
                    .into_iter()
                    .try_for_each(|clause| self.contextualize_locking(pc, clause))
            }
        }
    }

    /// `PT_insert_values_list`
    pub fn contextualize_values(
        &mut self,
        pc: &mut ParseContext,
        rows: PtInsertValuesList,
    ) -> Result<Vec<Vec<ItemId>>, Reported> {
        let mut out = Vec::with_capacity(rows.many_values.len());
        self.items.reserve(rows.many_values.iter().map(|row| row.len()).sum());
        for row in rows.many_values {
            let mut items = Vec::with_capacity(row.len());
            for value in row {
                items.push(self.itemize(pc, value)?);
            }
            out.push(items);
        }
        Ok(out)
    }

    /// A query block is complete: it belongs to what stands around it.
    fn end_of_block(&mut self, pc: &mut ParseContext) {
        pc.stack.pop();
        let expression = self.lex[pc.select].master.expect("it is part of a query");
        let is_first = self.lex[expression].query_blocks[0] == pc.select;
        let term = match self.lex[expression].query_term {
            Some(term) if is_first && self.lex[term].query_block == pc.select => term,
            _ => self.lex.add_query_term(QueryTerm::block(pc.select)),
        };
        pc.top().elts.push(term);
    }

    /// `PT_query_specification::do_contextualize`
    fn contextualize_query_specification(
        &mut self,
        pc: &mut ParseContext,
        node: PtQuerySpecification,
    ) -> Result<(), Reported> {
        pc.push(SurroundingContext::QuerySpecification, false);
        let select = pc.select;
        self.lex[select].parsing_place = ParsingContext::SelectList;
        if node.options & SELECT_HIGH_PRIORITY != 0 {
            self.lex.yacc_locks.lock_type = ThrLockType::ReadHighPriority;
            self.lex.yacc_locks.mdl_type = MdlType::SharedRead;
        }
        self.validate_base_options(select, node.options)?;
        self.lex[select].base_options = node.options;
        self.lex[select].active_options = node.options;
        let mut fields = Vec::with_capacity(node.item_list.value.len());
        for item in node.item_list.value {
            fields.push(self.itemize(pc, item)?);
        }
        self.lex[select].fields = fields;
        self.lex[select].parsing_place = ParsingContext::None;
        if let Some(into) = node.opt_into1 {
            self.contextualize_into(pc, into)?;
        }
        if !node.from_clause.is_empty() {
            for table in node.from_clause {
                self.contextualize_table(pc, table)?;
            }
            let first = self.lex[select].table_list.first().copied();
            let context = self.lex[select].context.expect("every block has one");
            self.lex[context].table_list = first;
            self.lex[context].first_name_resolution_table = first;
        }
        let where_cond = self.itemize_clause(pc, node.opt_where_clause, ParsingContext::Where)?;
        if let Some(group) = node.opt_group_clause {
            self.contextualize_group(pc, group)?;
        }
        let having_cond = self.itemize_clause(pc, node.opt_having_clause, ParsingContext::Having)?;
        self.lex[select].where_cond = where_cond;
        self.lex[select].having_cond = having_cond;
        self.lex[select].parsing_place = ParsingContext::SelectList;
        let mut windows = Vec::new();
        for window in node.opt_window_clause {
            let position = (self.lex[select].windows.len() + windows.len()) as u32 + 1;
            let window = self.contextualize_window(pc, window)?;
            self.lex.windows[window as usize].definition_position = Some(position);
            windows.push(window);
        }
        self.lex[select].windows.splice(0..0, windows);
        self.lex[select].parsing_place = ParsingContext::Qualify;
        self.lex[select].qualify_cond = self.itemize_clause(pc, node.opt_qualify_clause, ParsingContext::Qualify)?;
        self.lex[select].parsing_place = ParsingContext::None;
        self.end_of_block(pc);
        self.contextualize_hints(select, node.opt_hints.as_deref());
        self.lex[select].opt_hints = node.opt_hints;
        Ok(())
    }

    /// `PT_hint_list::do_contextualize`, of MAX_EXECUTION_TIME only
    pub fn contextualize_hints(&mut self, select: QueryBlockId, hints: Option<&PtHintList>) {
        let is_program = self.thd.in_stored_program;
        let is_top = self
            .lex
            .unit
            .is_some_and(|unit| self.lex[unit].query_blocks[0] == select);
        let is_view = self.lex.sql_command == Sqlcom::CreateView;
        for hint in hints.iter().flat_map(|list| &list.hints) {
            let PtHint::MaxExecutionTime { milliseconds } = hint else {
                continue;
            };
            if self.lex.sql_command != Sqlcom::Select || is_program || !is_top {
                if !is_view && !self.thd.is_resolved_again {
                    self.thd
                        .push_warning(Severity::Warning, ER_WARN_UNSUPPORTED_MAX_EXECUTION_TIME, &[]);
                }
            } else if self.lex.max_execution_time.is_none() {
                self.lex.max_execution_time = Some(*milliseconds);
            } else if !self.thd.is_resolved_again {
                let hint = format!("MAX_EXECUTION_TIME({milliseconds})");
                self.thd
                    .push_warning(Severity::Warning, ER_WARN_CONFLICTING_HINT, &[hint.as_str().into()]);
            }
        }
    }

    /// `Query_block::validate_base_options`
    fn validate_base_options(&mut self, block: QueryBlockId, options: u64) -> Result<(), Reported> {
        if options & SELECT_DISTINCT != 0 && options & SELECT_ALL != 0 {
            return Err(self.thd.my_error(ER_WRONG_USAGE, &["ALL".into(), "DISTINCT".into()]));
        }
        // `validate_outermost_option`
        let is_outermost = self
            .lex
            .unit
            .is_some_and(|unit| self.lex[unit].query_blocks[0] == block);
        for (option, name) in [
            (SELECT_HIGH_PRIORITY, "HIGH_PRIORITY"),
            (OPTION_BUFFER_RESULT, "SQL_BUFFER_RESULT"),
            (OPTION_FOUND_ROWS, "SQL_CALC_FOUND_ROWS"),
        ] {
            if options & option != 0 && !is_outermost {
                return Err(self.thd.my_error(ER_CANT_USE_OPTION_HERE, &[name.into()]));
            }
        }
        Ok(())
    }

    /// `PT_query_expression::do_contextualize`
    fn contextualize_query_expression(
        &mut self,
        pc: &mut ParseContext,
        node: PtQueryExpression,
    ) -> Result<(), Reported> {
        let can_absorb = node
            .body
            .can_absorb_order_and_limit(node.order.is_some(), node.limit.is_some());
        pc.push(SurroundingContext::QueryExpression, node.order.is_some());
        if let Some(with) = node.with_clause {
            self.contextualize_with(pc, *with)?;
        }
        self.contextualize_query(pc, node.body)?;
        let mut level = pc.stack.pop().expect("it was pushed");
        let mut expr = *level.elts.last().expect("a query");
        let term_type = self.lex[expr].term_type;
        let expression = self.lex[pc.select].master.expect("it is part of a query");
        match term_type {
            QueryTermType::QueryBlock => {
                if node.order.is_some() || node.limit.is_some() {
                    if can_absorb {
                        self.contextualize_order_and_limit(pc, node.order, node.limit)?;
                    } else {
                        unreachable!("the parser has wrapped such a query");
                    }
                }
            }
            QueryTermType::Unary => {
                let block = self.lex.create_post_processing_block(expression, true);
                self.lex[expr].query_block = block;
                self.contextualize_outer_order_and_limit(pc, block, node.order, node.limit)?;
            }
            _ => {
                let block = self.lex[expr].query_block;
                if self.lex[block].is_ordered() || self.lex[block].has_limit() {
                    expr = self.lex.new_unary(expr);
                    let block = self.lex.create_post_processing_block(expression, true);
                    self.lex[expr].query_block = block;
                }
                let block = self.lex[expr].query_block;
                self.contextualize_outer_order_and_limit(pc, block, node.order, node.limit)?;
            }
        }
        if pc.top().context == SurroundingContext::QueryExpression {
            expr = self.lex.new_unary(expr);
        }
        if matches!(term_type, QueryTermType::QueryBlock | QueryTermType::Unary) {
            let upper = pc.stack.pop().expect("there is an outer level");
            level.elts.pop();
            if matches!(upper.context, SurroundingContext::SetOperation(..)) {
                level = upper;
            }
            pc.stack.push(level);
        }
        pc.top().elts.push(expr);
        Ok(())
    }

    /// `PT_order` and `PT_limit_clause` of a query with parentheses or a set operation: they belong to its own block.
    fn contextualize_outer_order_and_limit(
        &mut self,
        pc: &mut ParseContext,
        block: QueryBlockId,
        order: Option<PtOrderList>,
        limit: Option<PtLimitClause>,
    ) -> Result<(), Reported> {
        let saved = std::mem::replace(&mut pc.select, block);
        self.lex.push_context(self.lex[block].context);
        let result = self.contextualize_order_and_limit(pc, order, limit);
        self.lex.pop_context();
        pc.select = saved;
        result
    }

    pub fn contextualize_order_and_limit(
        &mut self,
        pc: &mut ParseContext,
        order: Option<PtOrderList>,
        limit: Option<PtLimitClause>,
    ) -> Result<(), Reported> {
        if let Some(order) = order {
            self.lex[pc.select].parsing_place = ParsingContext::OrderBy;
            self.lex.where_ = "global ORDER clause";
            let list = self.contextualize_order_list(pc, order)?;
            self.lex[pc.select].order_list = list;
            self.lex[pc.select].parsing_place = ParsingContext::None;
            self.lex.where_ = crate::sql_resolver::DEFAULT_WHERE;
        }
        if let Some(limit) = limit {
            self.contextualize_limit(pc, limit)?;
        }
        Ok(())
    }

    /// `PT_order_list`
    pub fn contextualize_order_list(
        &mut self,
        pc: &mut ParseContext,
        list: PtOrderList,
    ) -> Result<Vec<Order>, Reported> {
        let mut out = Vec::with_capacity(list.value.len());
        for order in list.value {
            let item = self.itemize(pc, order.item)?;
            let direction = match order.direction {
                parser::EnumOrder::Desc => OrderDirection::Desc,
                _ => OrderDirection::Asc,
            };
            out.push(Order::new(self.items, item, direction));
        }
        Ok(out)
    }

    /// `PT_limit_clause`
    pub fn contextualize_limit(&mut self, pc: &mut ParseContext, node: PtLimitClause) -> Result<(), Reported> {
        let uses = self.lex.sp_variable_uses.len();
        let mut offset = None;
        let mut opt_offset = node.opt_offset;
        if node.is_offset_first
            && let Some(o) = opt_offset.take()
        {
            offset = Some(self.itemize(pc, o)?);
        }
        let limit = self.itemize(pc, node.limit)?;
        if let Some(o) = opt_offset {
            offset = Some(self.itemize(pc, o)?);
        }
        self.lex.sp_variable_uses[uses..]
            .iter_mut()
            .for_each(|u| u.is_limit = true);
        self.lex[pc.select].select_limit = Some(limit);
        self.lex[pc.select].offset_limit = offset;
        self.lex.binlog_stmt_flags |= BINLOG_STMT_UNSAFE_LIMIT;
        Ok(())
    }

    /// `PT_group::do_contextualize`
    fn contextualize_group(&mut self, pc: &mut ParseContext, node: PtGroup) -> Result<(), Reported> {
        let select = pc.select;
        self.lex[select].parsing_place = ParsingContext::GroupBy;
        let (olap, wrong_usage, max) = match node.olap {
            parser::OlapType::Unspecified => (OlapType::Unspecified, "", 0),
            parser::OlapType::Rollup => (OlapType::Rollup, "WITH ROLLUP", 127),
            parser::OlapType::Cube => (OlapType::Cube, "CUBE", 7),
            parser::OlapType::GroupingSets => (OlapType::GroupingSets, "GROUPING SETS", 128),
        };
        if olap != OlapType::Unspecified && self.lex[select].is_global_options {
            let args = [wrong_usage.into(), "global union parameters".into()];
            return Err(self.thd.my_error(ER_WRONG_USAGE, &args));
        }
        self.lex[select].olap = olap;
        let sets = node.group_list.len();
        for list in node.group_list {
            let list = self.contextualize_order_list(pc, list)?;
            self.lex[select].group_list.extend(list);
        }
        if olap != OlapType::Unspecified {
            let elements = self.lex[select].group_list.len();
            let (count, numbers) = match olap {
                OlapType::GroupingSets => (sets, sets),
                OlapType::Cube => (elements, 1 << elements.min(max + 1)),
                _ => (elements, elements + 1),
            };
            if count > max {
                let name = if olap == OlapType::Rollup {
                    "ROLLUP"
                } else {
                    wrong_usage
                };
                let args = [name.into(), (max as i64).into()];
                return Err(self.thd.my_error(ER_TOO_MANY_GROUP_BY_MODIFIER_BRANCHES, &args));
            }
            self.lex[select].number_of_grouping_sets = numbers as u32;
            if olap == OlapType::Cube || olap == OlapType::GroupingSets && sets > 1 {
                self.lex.only_in_secondary_engine = Some(wrong_usage);
            }
        }
        for order in &mut self.lex[select].group_list {
            order.direction = OrderDirection::NotRelevant;
        }
        self.lex[select].parsing_place = ParsingContext::None;
        Ok(())
    }

    /// `PT_window::contextualize`: gives the number of the window in `Lex::windows`.
    pub(crate) fn contextualize_window(&mut self, pc: &mut ParseContext, node: PtWindow) -> Result<u32, Reported> {
        let list = |r: &mut Self, pc: &mut ParseContext, list: Option<PtOrderList>| match list {
            Some(list) => r.contextualize_order_list(pc, list),
            None => Ok(Vec::new()),
        };
        let partition_by = list(self, pc, node.partition_by)?;
        let order_by = list(self, pc, node.order_by)?;
        let frame = match node.frame {
            None => None,
            Some(frame) => Some(WindowFrame {
                unit: frame.unit,
                from: self.contextualize_border(pc, frame.from)?,
                to: self.contextualize_border(pc, frame.to)?,
                originally_absent: frame.originally_absent,
                exclusion: frame.exclusion,
            }),
        };
        self.lex.windows.push(Window {
            is_last: false,
            name: node.name.as_ref().map(boxed),
            partition_by,
            order_by,
            frame,
            inherit_from: node.inherit_from.as_ref().map(boxed),
            is_reference: node.is_reference,
            ..Default::default()
        });
        Ok(self.lex.windows.len() as u32 - 1)
    }

    fn contextualize_border(&mut self, pc: &mut ParseContext, node: PtBorder) -> Result<WindowBorder, Reported> {
        Ok(WindowBorder {
            border_type: node.border_type,
            value: node.value.map(|value| self.itemize(pc, value)).transpose()?,
            int_type: node.int_type,
        })
    }

    /// `PT_into_destination::contextualize`
    fn contextualize_into(&mut self, pc: &mut ParseContext, into: Box<PtIntoDestination>) -> Result<(), Reported> {
        if !self.lex.parsing_options.allows_select_into {
            if matches!(self.lex.sql_command, Sqlcom::ShowCreate | Sqlcom::CreateView) {
                return Err(self.thd.my_error(ER_VIEW_SELECT_CLAUSE, &["INTO".into()]));
            }
            return Err(self.syntax_error_at(into.pos));
        }
        self.lex.set_uncacheable(pc.select, UNCACHEABLE_SIDEEFFECT);
        self.lex.result = Some(into);
        Ok(())
    }

    /// `Parse_context::error`: a syntax error found after the syntax was accepted.
    pub(crate) fn syntax_error_at(&mut self, pos: parser::Pos) -> Reported {
        const ERR_TEXT: usize = 80;
        let raw = self.thd.query().cloned();
        let text = raw.as_deref().unwrap_or_default();
        let at = (pos.raw.start as usize).min(text.len());
        let line = 1 + text[..at].iter().filter(|&&c| c == b'\n').count();
        let mut near = strings::SqlString::default();
        let cs = self
            .thd
            .variables
            .character_set_client
            .get()
            .unwrap_or(system_charset_info);
        near.copy_converted(&text[at..text.len().min(at + ERR_TEXT)], cs, system_charset_info);
        let language = self.thd.message_language;
        let args = [
            errors::text_in(ER_SYNTAX_ERROR, language).into(),
            near.as_bytes().into(),
            (line as i64).into(),
        ];
        self.thd.my_error(ER_PARSE_ERROR, &args)
    }

    // Set operations.

    /// `PT_set_operation::contextualize_setop`
    fn contextualize_setop(&mut self, pc: &mut ParseContext, node: PtSetOperation) -> Result<(), Reported> {
        let (setop_type, is_distinct) = (node.setop_type, node.is_distinct);
        pc.push(SurroundingContext::SetOperation(setop_type, is_distinct), false);
        for (i, query) in node.list.into_iter().enumerate() {
            if i > 0 {
                pc.select = self.new_set_operation_query(pc.select)?;
            }
            self.contextualize_query(pc, query)?;
            if i > 0 {
                self.lex.pop_context();
            }
        }
        let level = pc.stack.pop().expect("it was pushed");
        let mut term = QueryTerm::block(pc.select);
        term.term_type = match setop_type {
            SetopType::Union => QueryTermType::Union,
            SetopType::Except => QueryTermType::Except,
            SetopType::Intersect => QueryTermType::Intersect,
        };
        self.merge_descendants(pc, &mut term, level.elts, setop_type, is_distinct);
        let expression = self.lex[pc.select].master.expect("it is part of a query");
        term.query_block = self.lex.create_post_processing_block(expression, false);
        let term = self.lex.add_query_term(term);
        pc.top().elts.push(term);
        Ok(())
    }

    /// `PT_set_operation::merge_descendants`: `(a UNION b) UNION c` is one operation of three, where that says the same.
    fn merge_descendants(
        &mut self,
        pc: &ParseContext,
        setop: &mut QueryTerm,
        elts: Vec<QueryTermId>,
        op: SetopType,
        is_distinct: bool,
    ) {
        const NONE: usize = usize::MAX;
        let (mut count, mut last_distinct, mut first_distinct) = (0, 0, NONE);
        let is_union_all_at_top = pc.is_top_level_union_all(op);
        for elt in elts {
            let lower = &self.lex[elt];
            let (len, lower_first, lower_last) = (lower.children.len(), lower.first_distinct, lower.last_distinct);
            let has_limit = self.lex[lower.query_block].has_limit();
            let is_same = lower.term_type == setop.term_type && !(op == SetopType::Except && count > 0);
            let lower_first = (lower_first != NONE).then_some(lower_first);
            let merge = if is_distinct {
                is_same && !has_limit
            } else if !is_same || has_limit {
                false
            } else if count == 0 || lower_last == 0 || op == SetopType::Intersect {
                if lower_last > 0 {
                    !is_union_all_at_top
                } else {
                    op != SetopType::Intersect
                }
            } else {
                false
            };
            if merge {
                if is_distinct {
                    if let Some(first) = lower_first.filter(|first| first + count < first_distinct) {
                        first_distinct = count + first;
                    } else if first_distinct == NONE {
                        first_distinct = len;
                    }
                    last_distinct = count + len - 1;
                } else {
                    if let Some(first) = lower_first.filter(|_| first_distinct == NONE) {
                        first_distinct = count + first;
                    }
                    if lower_last > 0 {
                        last_distinct = count + lower_last;
                    }
                }
                count += len;
                let children = self.lex[elt].children.clone();
                setop.children.extend(children);
                continue;
            }
            count += 1;
            if is_distinct {
                if first_distinct == NONE && !(is_same && has_limit) {
                    first_distinct = 1;
                }
                last_distinct = count - 1;
            }
            setop.children.push(elt);
        }
        if last_distinct > 0 && op == SetopType::Intersect {
            last_distinct = setop.children.len() - 1;
        }
        setop.last_distinct = last_distinct;
        setop.first_distinct = first_distinct;
    }

    /// `PT_locking_clause::do_contextualize`
    fn contextualize_locking(&mut self, pc: &mut ParseContext, node: PtLockingClause) -> Result<(), Reported> {
        if self.lex.is_explain {
            return Ok(());
        }
        let action = match node.locked_row_action {
            LockedRowAction::Wait => ThrLockedRowAction::Wait,
            LockedRowAction::Skip => {
                self.lex.binlog_stmt_flags |= BINLOG_STMT_UNSAFE_SKIP_LOCKED;
                ThrLockedRowAction::Skip
            }
            LockedRowAction::Nowait => {
                self.lex.binlog_stmt_flags |= BINLOG_STMT_UNSAFE_NOWAIT;
                ThrLockedRowAction::Nowait
            }
        };
        let lock_type = match node.lock_strength {
            LockStrength::Update => ThrLockType::Write,
            LockStrength::Share => ThrLockType::ReadWithSharedLocks,
        };
        self.lex.safe_to_cache_query = false;
        let tables = self.lex[pc.select].table_list.clone();
        let Some(names) = node.tables else {
            for t in tables {
                if self.lex[t].is_derived() {
                    continue;
                }
                if self.lex[t].lock_type != ThrLockType::ReadDefault {
                    let alias = self.lex[t].alias.clone();
                    return Err(self.thd.my_error(ER_DUPLICATE_TABLE_LOCK, &[(&alias[..]).into()]));
                }
                self.lex.set_lock_for_table(t, lock_type, action);
            }
            return Ok(());
        };
        for name in names {
            // `find_table_by_name`
            let found = tables.iter().copied().find(|&t| {
                let t = &self.lex[t];
                name.db.as_ref().is_none_or(|db| db.is_empty() || *t.db == **db) && *t.alias == *name.table
            });
            let error = match found {
                None => ER_UNRESOLVED_TABLE_LOCK,
                Some(t) if self.lex[t].lock_type != ThrLockType::ReadDefault => ER_DUPLICATE_TABLE_LOCK,
                Some(t) => {
                    self.lex.set_lock_for_table(t, lock_type, action);
                    continue;
                }
            };
            let mut text = Vec::new();
            let mut p = Printer::new(self.items, self.thd, &mut text, 0);
            if let Some(db) = name.db.as_ref().filter(|db| !db.is_empty()) {
                p.identifier(db);
                p.text(".");
            }
            p.identifier(&name.table);
            return Err(self.thd.my_error(error, &[(&text).into()]));
        }
        Ok(())
    }

    /// `PT_with_clause::do_contextualize`: only noted; a table that names an element takes it apart.
    pub fn contextualize_with(&mut self, pc: &ParseContext, node: PtWithClause) -> Result<(), Reported> {
        let source = SourceText {
            text: self.lex.text.clone(),
            param_positions: self.lex.param_positions.clone(),
            first_param: self.lex.first_param,
        };
        let params_before = |at: u32| source.first_param + source.param_positions.partition_point(|&p| p < at) as u32;
        let mut list = Vec::with_capacity(node.list.len());
        for element in node.list {
            if list
                .iter()
                .any(|e: &CommonTableExpr| *e.name == *element.name.as_bytes())
            {
                return Err(self.thd.my_error(ER_NONUNIQ_TABLE, &[element.name.as_bytes().into()]));
            }
            list.push(CommonTableExpr {
                tmp_tables: Vec::new(),
                name: boxed(&element.name),
                column_names: element.column_names.iter().map(boxed).collect(),
                subq_text: self.lex.text[element.subq_text.range()].into(),
                first_param: params_before(element.subq_node.pos.raw.start),
                source: source.clone(),
                subq_node: Some(element.subq_node),
                program: element.program,
                references: Vec::new(),
                recursive: false,
            });
        }
        self.lex.with_clauses.push(WithClause {
            recursive: node.recursive,
            list,
            most_inner_in_parsing: None,
        });
        let expression = self.lex[pc.select].master.expect("it is part of a query");
        self.lex[expression].with_clause = Some(self.lex.with_clauses.len() as u32 - 1);
        Ok(())
    }

    /// `PT_subquery::do_contextualize`: gives the query expression.
    pub(crate) fn contextualize_subquery(
        &mut self,
        pc: &mut ParseContext,
        node: PtSubquery,
    ) -> Result<QueryExpressionId, Reported> {
        if !self.lex.parsing_options.allows_subquery || self.lex.sql_command == Sqlcom::Purge {
            return Err(self.syntax_error_at(node.pos));
        }
        let child = self.new_query(Some(pc.select))?;
        let mut inner = ParseContext::new(child);
        inner.push(SurroundingContext::Subquery, false);
        let has_into = node.qe.has_into_clause();
        self.contextualize_query(&mut inner, node.qe)?;
        if has_into {
            return Err(self.thd.my_error(ER_MISPLACED_INTO, &[]));
        }
        self.finalize_query_expression(&mut inner)?;
        self.lex.pop_context();
        let expression = self.lex[child].master.expect("it is part of a query");
        let sums = self.lex[child].n_sum_items;
        self.lex[pc.select].n_child_sum_items += sums;
        for block in self.lex[expression].query_blocks.clone() {
            let (fields, items) = (
                self.lex[block].select_n_where_fields,
                self.lex[block].select_n_having_items,
            );
            self.lex[pc.select].select_n_where_fields += fields;
            self.lex[pc.select].select_n_having_items += items;
        }
        Ok(expression)
    }

    // Tables.

    /// `PT_table_reference::contextualize`: gives the table or the join.
    pub fn contextualize_table(&mut self, pc: &mut ParseContext, table: TableReference) -> Result<TableId, Reported> {
        self.thd.check_stack_overrun(STACK_MIN_SIZE)?;
        let PtTableReference { kind, .. } = table.into_inner();
        match kind {
            TableReferenceKind::TableFactorTableIdent(node) => self.contextualize_table_ident(pc, node),
            TableReferenceKind::TableFactorFunction(node) => self.contextualize_table_function(pc, node),
            TableReferenceKind::TableReferenceListParens { table_list } => {
                let count = table_list.len();
                for table in table_list {
                    self.contextualize_table(pc, table)?;
                }
                Ok(self.lex.nest_last_join(pc.select, count))
            }
            TableReferenceKind::DerivedTable(node) => self.contextualize_derived_table(pc, node),
            TableReferenceKind::TableFactorJoinedTable { joined_table } => {
                self.lex.init_nested_join(pc.select);
                let table = self.contextualize_table(pc, joined_table)?;
                self.lex.end_nested_join(pc.select);
                Ok(table)
            }
            TableReferenceKind::JoinedTable(node) => self.contextualize_joined_table(pc, node),
        }
    }

    fn contextualize_table_ident(
        &mut self,
        pc: &mut ParseContext,
        node: PtTableFactorTableIdent,
    ) -> Result<TableId, Reported> {
        let select = pc.select;
        if self.lex[select].table_list.len() >= MAX_TABLES as usize {
            return Err(self.thd.my_error(ER_TOO_MANY_TABLES, &[MAX_TABLES.into()]));
        }
        let table = self.add_table_to_list(
            select,
            NewTable {
                name: Some(node.table_ident),
                alias: node.opt_table_alias.as_deref().map(Into::into),
                lock_type: self.lex.yacc_locks.lock_type,
                mdl_type: self.lex.yacc_locks.mdl_type,
                find_cte: true,
                ..Default::default()
            },
        )?;
        self.lex[table].index_hints = node.opt_key_definition.unwrap_or_default();
        self.lex[table].partition_names = node.opt_use_partition.map(|l| l.iter().map(boxed).collect());
        if let Some(sample) = node.opt_tablesample {
            let percentage = self.itemize(pc, sample.sample_percentage)?;
            self.lex[table].sampling_percentage = Some(percentage);
            self.lex.only_in_secondary_engine = Some("TABLESAMPLE");
        }
        self.lex.add_joined_table(select, table);
        Ok(table)
    }

    /// `PT_derived_table::do_contextualize`
    fn contextualize_derived_table(
        &mut self,
        pc: &mut ParseContext,
        node: PtDerivedTable,
    ) -> Result<TableId, Reported> {
        let select = pc.select;
        self.lex[select].parsing_place = ParsingContext::Derived;
        if !node.lateral {
            let outer = self.lex[self.lex[select].context.expect("every block has one")].outer_context;
            self.lex.push_context(outer);
        }
        let expression = self.contextualize_subquery(pc, *node.subquery)?;
        if !node.lateral {
            self.lex.pop_context();
        }
        self.lex[select].parsing_place = ParsingContext::None;
        let table = self.add_table_to_list(
            select,
            NewTable {
                derived: Some(expression),
                alias: Some(boxed(&node.table_alias)),
                lock_type: ThrLockType::Read,
                ..Default::default()
            },
        )?;
        if !node.column_names.is_empty() {
            self.lex[table].derived_column_names = Some(node.column_names.iter().map(boxed).collect());
        }
        if node.lateral {
            self.lex[expression].m_lateral_deps = OUTER_REF_TABLE_BIT;
        }
        self.lex.add_joined_table(select, table);
        Ok(table)
    }

    /// `PT_joined_table` and the classes made from it.
    fn contextualize_joined_table(&mut self, pc: &mut ParseContext, node: PtJoinedTable) -> Result<TableId, Reported> {
        use parser::{JTT_LEFT, JTT_NATURAL, JTT_RIGHT, JTT_STRAIGHT};
        let select = pc.select;
        let (mut join_type, mut left, mut right) = (node.join_type, node.left, node.right);
        let was_right_join = join_type & JTT_RIGHT != 0;
        if was_right_join {
            join_type = join_type & !JTT_RIGHT | JTT_LEFT;
            std::mem::swap(&mut left, &mut right);
        }
        let left = self.contextualize_table(pc, left)?;
        let right = self.contextualize_table(pc, right)?;
        if join_type & JTT_LEFT != 0 {
            self.lex[right].outer_join = true;
            if was_right_join {
                self.lex[right].join_order_swapped = true;
                self.lex[select].m_right_joins = true;
            }
        }
        let mut using = None;
        match node.condition {
            JoinCondition::On(on) => {
                // `push_new_name_resolution_context`
                let context = NameResolutionContext {
                    first_name_resolution_table: Some(self.first_leaf_for_name_resolution(left)),
                    last_name_resolution_table: Some(self.last_leaf_for_name_resolution(right)),
                    query_block: Some(select),
                    outer_context: self.lex.current_context().and_then(|c| self.lex[c].outer_context),
                    ..Default::default()
                };
                let context = self.lex.add_context(context);
                self.lex[select].first_context.push(context);
                self.lex.push_context(Some(context));
                self.lex[select].parsing_place = ParsingContext::On;
                let on = self.itemize(pc, on)?;
                let on = self.items.make_condition(on);
                self.add_join_on(right, on);
                let joined = self.lex[right].join_cond.expect("just added");
                self.items.apply_is_true(joined);
                self.lex.pop_context();
                self.lex[select].parsing_place = ParsingContext::None;
            }
            JoinCondition::Using(fields) => {
                self.lex[right].natural_join = Some(left);
                using = Some(fields.iter().map(boxed).collect());
            }
            JoinCondition::Natural => self.lex[right].natural_join = Some(left),
            JoinCondition::None => {}
        }
        if join_type & JTT_NATURAL != 0 {
            self.lex[right].natural_join = Some(left);
        }
        if join_type & JTT_STRAIGHT != 0 {
            self.lex[right].straight = true;
        }
        let nest = self.lex.nest_last_join(select, 2);
        self.lex[nest].join_using_fields = using;
        Ok(nest)
    }

    /// `Query_block::add_table_to_list`
    pub fn add_table_to_list(&mut self, block: QueryBlockId, new: NewTable) -> Result<TableId, Reported> {
        let lower_case = GLOBAL.lower_case_table_names.get() != 0;
        let mut table = TableRef {
            query_block: Some(block),
            is_alias: new.alias.is_some(),
            lock_type: new.lock_type,
            mdl_type: new.mdl_type,
            updating: new.updating,
            derived: new.derived,
            ..Default::default()
        };
        let mut find_cte = false;
        if let Some(name) = &new.name {
            let error = match check_table_name(&name.table) {
                IdentNameCheck::Ok => None,
                IdentNameCheck::Wrong => Some(ER_WRONG_TABLE_NAME),
                IdentNameCheck::TooLong => Some(ER_TOO_LONG_IDENT),
            };
            if let Some(error) = error.filter(|_| !new.is_name_of_alias) {
                return Err(self.thd.my_error(error, &[name.table.as_bytes().into()]));
            }
            table.alias = new.alias.unwrap_or_else(|| boxed(&name.table)).into();
            let mut table_name = name.table.to_vec();
            if lower_case {
                system_charset_info.casedn_str(&mut table_name);
            }
            table.table_name = table_name.into();
            match &name.db {
                Some(db) => {
                    table.db = self.check_and_convert_db_name(db)?.into();
                    table.is_fqtn = true;
                }
                None => find_cte = new.find_cte && !new.is_name_of_alias,
            }
        } else {
            table.table_name = if new.is_table_function {
                &b"json_table"[..]
            } else {
                b"*"
            }
            .into();
            table.alias = new.alias.expect("the grammar asks for one").into();
        }
        let has_database = table.is_fqtn || new.derived.is_some() || new.is_table_function;
        let id = self.lex.add_table_ref(table);
        if !(has_database || find_cte && self.find_common_table_expr(block, id)?) {
            // `LEX::copy_db_to`
            let Some(db) = self.thd.db().cloned() else {
                return Err(self.thd.my_error(ER_NO_DB_ERROR, &[]));
            };
            self.lex[id].db = db[..].into();
        }
        self.lex[id].set_tableno(0);
        if self.lex[id].is_base_table() && !new.is_table_function && is_infoschema_db(&self.lex[id].db) {
            if new.updating && !matches!(self.lex.sql_command, Sqlcom::Check | Sqlcom::Checksum) {
                let ctx = &self.thd.security_ctx;
                let (user, host) = (ctx.priv_user.clone(), ctx.priv_host.clone());
                let args = [(&user).into(), (&host).into(), "information_schema".into()];
                return Err(self.thd.my_error(ER_DBACCESS_DENIED_ERROR, &args));
            }
            self.lex[id].db = b"information_schema"[..].into();
            self.lex[id].table_name = self.lex[id].table_name.to_ascii_uppercase().into();
        }
        if new.lock_type != ThrLockType::Ignore {
            let skip = (self.lex.sql_command == Sqlcom::CreateView) as usize;
            let (alias, db) = (self.lex[id].alias.clone(), self.lex[id].db.clone());
            let table_alias_charset = if lower_case {
                system_charset_info
            } else {
                strings::my_charset_utf8mb3_bin
            };
            let exists = self.lex[block]
                .table_list
                .iter()
                .skip(skip)
                .any(|&t| table_alias_charset.strcasecmp(&self.lex[t].alias, &alias) == 0 && self.lex[t].db == db);
            if exists {
                return Err(self.thd.my_error(ER_NONUNIQ_TABLE, &[(&alias[..]).into()]));
            }
        }
        if let Some(&previous) = self.lex[block].table_list.last() {
            self.lex[previous].next_name_resolution_table = Some(id);
        }
        self.lex[block].table_list.push(id);
        self.lex.query_tables.push(id);
        if self.lex[id].is_derived() {
            self.lex[block].derived_table_count += 1;
        }
        Ok(id)
    }

    /// `Query_block::find_common_table_expr`: whether the table is one that a WITH clause around it defines; its query is taken apart then.
    fn find_common_table_expr(&mut self, block: QueryBlockId, table: TableId) -> Result<bool, Reported> {
        let mut select = block;
        let (with, element) = loop {
            let expression = self.lex[select].master.expect("it is part of a query");
            if let Some(with) = self.lex[expression].with_clause
                && let Some(element) = self.lookup_with(with, table)?
            {
                break (with, element);
            }
            match self.lex.outer_query_block(select) {
                Some(outer) => select = outer,
                None => return Ok(false),
            }
        };
        let place = with as usize;
        let is_first = self.lex.with_clauses[place].list[element as usize].subq_node.is_some();
        let n_variable_uses = self.lex.sp_variable_uses.len();
        let node = if self.lex[table].is_recursive_reference {
            self.reparse_common_table_expr(b"(select 0)", None, None)?
        } else {
            match self.lex.with_clauses[place].list[element as usize].subq_node.take() {
                Some(node) => (
                    *node,
                    self.lex.with_clauses[place].list[element as usize].source.clone(),
                ),
                None => {
                    let cte = &self.lex.with_clauses[place].list[element as usize];
                    let (text, first_param, program) = (cte.subq_text.clone(), cte.first_param, cte.program.clone());
                    self.reparse_common_table_expr(&text, Some(first_param), program.as_deref())?
                }
            }
        };
        self.lex[block].parsing_place = ParsingContext::Derived;
        let most_inner = self.lex.with_clauses[place].most_inner_in_parsing.replace(table);
        let outer = self.lex.outer_query_block(select).and_then(|_| {
            let context = self.lex[select].context.expect("every block has one");
            self.lex[context].outer_context
        });
        self.lex.push_context(outer);
        let saved = self.swap_source(node.1);
        let mut pc = ParseContext::new(block);
        let expression = self.contextualize_subquery(&mut pc, node.0)?;
        if !is_first {
            // They do not stand in the text that is logged.
            self.lex.sp_variable_uses.truncate(n_variable_uses);
        }
        self.swap_source(saved);
        self.lex.pop_context();
        self.lex.with_clauses[place].most_inner_in_parsing = most_inner;
        self.lex[block].parsing_place = ParsingContext::None;
        self.lex[table].is_alias = true;
        self.lex[table].derived = Some(expression);
        self.lex[table].db = Default::default();
        Ok(true)
    }

    /// The positions that come count in this text; gives the one before.
    fn swap_source(&mut self, source: SourceText) -> SourceText {
        SourceText {
            text: std::mem::replace(&mut self.lex.text, source.text),
            param_positions: std::mem::replace(&mut self.lex.param_positions, source.param_positions),
            first_param: std::mem::replace(&mut self.lex.first_param, source.first_param),
        }
    }

    /// `PT_with_clause::lookup`
    fn lookup_with(&mut self, with: u32, table: TableId) -> Result<Option<u32>, Reported> {
        let clause = &self.lex.with_clauses[with as usize];
        let (recursive, most_inner) = (clause.recursive, clause.most_inner_in_parsing);
        let right_bound = most_inner.and_then(|t| self.lex[t].common_table_expr);
        let block = self.lex[table].query_block.expect("a table of FROM");
        for i in 0..clause.list.len() as u32 {
            let in_self = right_bound == Some((with, i));
            if in_self && !recursive {
                return Ok(None);
            }
            // `PT_common_table_expr::match_table_ref`
            let name = self.lex.with_clauses[with as usize].list[i as usize].name.clone();
            if *self.lex[table].table_name != *name {
                if in_self {
                    return Ok(None);
                }
                continue;
            }
            let element = &mut self.lex.with_clauses[with as usize].list[i as usize];
            let mut allowed = true;
            if in_self {
                element.recursive = true;
                allowed = self.lex[block].recursive_reference.is_none();
                self.lex[block].recursive_reference = Some(table);
                self.lex[table].is_recursive_reference = true;
                let definition = self.lex[most_inner.expect("in its definition")].query_block;
                allowed &= self.lex.outer_query_block(block) == definition;
            } else {
                element.references.push(table);
                if !element.column_names.is_empty() {
                    let names = element.column_names.clone();
                    self.lex[table].derived_column_names = Some(names);
                }
            }
            self.lex[table].common_table_expr = Some((with, i));
            if !allowed {
                let args = [(&name[..]).into()];
                return Err(self.thd.my_error(ER_CTE_RECURSIVE_REQUIRES_SINGLE_REFERENCE, &args));
            }
            return Ok(Some(i));
        }
        Ok(None)
    }
}

/// What `add_table_to_list` is told of a table.
#[derive(Default)]
pub struct NewTable {
    /// `None`: a derived table.
    pub name: Option<TableIdent>,
    pub derived: Option<QueryExpressionId>,
    pub alias: Option<Box<[u8]>>,
    pub lock_type: ThrLockType,
    pub mdl_type: MdlType,
    /// `TL_OPTION_UPDATING`
    pub updating: bool,
    /// `TL_OPTION_ALIAS`: it names an alias of another list, as the targets of DELETE do.
    pub is_name_of_alias: bool,
    /// A WITH clause may define it.
    pub find_cte: bool,
    /// It has no name, as a derived table has none.
    pub is_table_function: bool,
}
