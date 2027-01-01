// Copyright (c) 2011, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/opt_explain_json.cc.

//! EXPLAIN FORMAT=JSON in version 1: what is said about the tables is gathered in a tree of contexts, and written when it is complete.

use crate::opt_explain_format::{Ctx, ModType, QepRow, SortFlags};
use crate::opt_trace::OptTrace;
use item::QueryExpressionId;

/// `subquery_list_enum`, and the names of the lists in the order in which they are written.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SubqueryList {
    SelectList,
    UpdateValue,
    InsertValues,
    InsertUpdate,
    Having,
    OptimizedAway,
    OrderBy,
    GroupBy,
}

const LIST_NAMES: [&str; 8] = [
    "select_list_subqueries",
    "update_value_subqueries",
    "insert_values_subqueries",
    "insert_update_subqueries",
    "having_subqueries",
    "optimized_away_subqueries",
    "order_by_subqueries",
    "group_by_subqueries",
];

const QUERY_BLOCK: &str = "query_block";
const USING_TMP_TABLE: &str = "using_temporary_table";

/// `context` and the classes derived from it, told apart by `ctx`.
#[derive(Debug)]
pub(crate) struct Context {
    ctx: Ctx,
    /// `None`: an object without a key.
    name: Option<&'static str>,
    parent: Option<usize>,
    row: QepRow,
    flags: SortFlags,
    /// `subquery_ctx::subquery`
    child: Option<usize>,
    lists: [Vec<usize>; 8],
    join_tabs: Vec<usize>,
    sort: Option<usize>,
    window: Option<usize>,
    where_subquery_units: Vec<QueryExpressionId>,
    where_subqueries: Vec<usize>,
    derived_from: Vec<usize>,
    is_hidden_id: bool,
    query_specs: Vec<usize>,
    setop_result: Option<usize>,
}

/// `Explain_format_JSON`
#[derive(Debug, Default)]
pub(crate) struct ExplainFormatJson {
    pub contexts: Vec<Context>,
    pub current: usize,
    pub end_markers: bool,
    pub text: Vec<u8>,
}

/// What kind of class a context is of.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Class {
    Subquery,
    SetOp,
    SetOpResult,
    Table,
    Join,
}

fn class_of(ctx: Ctx) -> Class {
    use Ctx::*;
    match ctx {
        Join | OrderBy | GroupBy | Distinct | BufferResult | Window | Materialization | DuplicatesWeedout => {
            Class::Join
        }
        QepTab | Message => Class::Table,
        Union | Intersect | Except | Unary => Class::SetOp,
        UnionResult | IntersectResult | ExceptResult | UnaryResult => Class::SetOpResult,
        _ => Class::Subquery,
    }
}

fn name_of(ctx: Ctx) -> Option<&'static str> {
    use Ctx::*;
    Some(match ctx {
        Join | Union | Intersect | Except | Unary => QUERY_BLOCK,
        OrderBy => "ordering_operation",
        GroupBy => "grouping_operation",
        Distinct | DuplicatesWeedout => "duplicates_removal",
        BufferResult => "buffer_result",
        Window => "windowing",
        QepTab | Message | Materialization => "table",
        UnionResult => "union_result",
        IntersectResult => "intersect_result",
        ExceptResult => "except_result",
        UnaryResult => "unary_result",
        Derived => "materialized_from_subquery",
        _ => return None,
    })
}

/// The list of subqueries that belongs to a clause.
fn own_list(ctx: Ctx) -> Option<SubqueryList> {
    match ctx {
        Ctx::OrderBy => Some(SubqueryList::OrderBy),
        Ctx::GroupBy => Some(SubqueryList::GroupBy),
        _ => None,
    }
}

/// `print_cost`
fn cost(value: f64) -> String {
    if value < 100_000_000_000_000.0 {
        format!("{value:.2}")
    } else {
        crate::opt_trace::format_g(value, 14)
    }
}

/// Of a table alone: a message has no `get_mod_type`.
fn is_insert(c: &Context) -> bool {
    c.ctx == Ctx::QepTab && matches!(c.row.mod_type, ModType::Insert | ModType::Replace)
}

/// `add_string_array`
fn add_strings(json: &mut OptTrace, name: &'static str, strings: &[String]) {
    if !strings.is_empty() {
        json.array(Some(name), |json| strings.iter().for_each(|s| json.add_text(None, s)));
    }
}

/// `qep_row::format_extra`
fn format_extra(row: &QepRow, json: &mut OptTrace) {
    for (tag, data) in &row.extra {
        let name = tag.names().1;
        match data {
            Some(data) => json.add_text(Some(name), data),
            None => json.add(name, true),
        }
    }
}

impl ExplainFormatJson {
    pub fn entry(&mut self) -> &mut QepRow {
        let current = self.current;
        &mut self.contexts[current].row
    }

    pub fn entry_of(&mut self, context: usize) -> &mut QepRow {
        &mut self.contexts[context].row
    }

    pub fn begin_context(&mut self, ctx: Ctx, subquery: Option<QueryExpressionId>, flags: SortFlags) {
        let parent = (!self.contexts.is_empty()).then_some(self.current);
        let new = self.contexts.len();
        self.contexts.push(Context {
            ctx,
            name: name_of(ctx),
            parent,
            row: QepRow::default(),
            flags,
            child: None,
            lists: Default::default(),
            join_tabs: Vec::new(),
            sort: None,
            window: None,
            where_subquery_units: Vec::new(),
            where_subqueries: Vec::new(),
            derived_from: Vec::new(),
            is_hidden_id: false,
            query_specs: Vec::new(),
            setop_result: None,
        });
        self.current = new;
        let Some(parent) = parent else {
            return;
        };
        use Ctx::*;
        match ctx {
            OrderBy | GroupBy | Distinct | BufferResult => self.contexts[parent].sort = Some(new),
            Window => self.contexts[parent].window = Some(new),
            QepTab | Materialization | DuplicatesWeedout | Message => {
                self.contexts[parent].join_tabs.push(new);
            }
            SelectList => self.add_subquery(parent, SubqueryList::SelectList, new),
            UpdateValue => self.add_subquery(parent, SubqueryList::UpdateValue, new),
            InsertValues => self.add_subquery(parent, SubqueryList::InsertValues, new),
            InsertUpdate => self.add_subquery(parent, SubqueryList::InsertUpdate, new),
            OptimizedAwaySubquery => self.add_subquery(parent, SubqueryList::OptimizedAway, new),
            Having | Qualify => self.add_subquery(parent, SubqueryList::Having, new),
            OrderBySq => self.add_subquery(parent, SubqueryList::OrderBy, new),
            GroupBySq => self.add_subquery(parent, SubqueryList::GroupBy, new),
            Where => {
                self.add_where_subquery(parent, new, subquery);
            }
            Union | Intersect | Except | Unary | QuerySpec if class_of(self.contexts[parent].ctx) == Class::SetOp => {
                self.contexts[parent].query_specs.push(new);
            }
            UnionResult | IntersectResult | ExceptResult | UnaryResult => {
                self.contexts[parent].setop_result = Some(new)
            }
            _ => {}
        }
        self.contexts[parent].child = Some(new);
    }

    pub fn end_context(&mut self, ctx: Ctx) {
        let current = self.current;
        match self.contexts[current].parent {
            None => {
                let mut json = OptTrace {
                    end_markers: self.end_markers,
                    ..Default::default()
                };
                json.object(None, |json| self.format(current, json));
                self.text = json.into_text();
            }
            Some(parent) => {
                if ctx == Ctx::Derived {
                    self.find_and_set_derived(parent, current);
                }
                self.current = parent;
            }
        }
    }

    /// `register_where_subquery`
    pub fn register_where_subquery(&mut self, unit: QueryExpressionId) {
        let units = &mut self.contexts[self.current].where_subquery_units;
        if !units.contains(&unit) {
            units.push(unit);
        }
    }

    fn inner(&self, c: usize) -> Option<usize> {
        self.contexts[c].sort.or(self.contexts[c].window)
    }

    fn add_subquery(&mut self, c: usize, list: SubqueryList, subquery: usize) {
        let ctx = self.contexts[c].ctx;
        let class = class_of(ctx);
        if own_list(ctx) == Some(list) || class != Class::Join {
            self.contexts[c].lists[list as usize].push(subquery);
        } else if let Some(inner) = self.inner(c) {
            self.add_subquery(inner, list, subquery);
        } else if matches!(list, SubqueryList::OrderBy | SubqueryList::GroupBy) {
            let takes = |&t: &usize| {
                let ctx = self.contexts[t].ctx;
                own_list(ctx).is_some() || ctx == Ctx::Message
            };
            match self.contexts[c].join_tabs.iter().copied().find(takes) {
                Some(t) if self.contexts[t].ctx != Ctx::Message => self.add_subquery(t, list, subquery),
                _ => self.contexts[c].lists[list as usize].push(subquery),
            }
        } else {
            self.contexts[c].lists[list as usize].push(subquery);
        }
    }

    /// `None`: it is not one of the condition of this table.
    fn add_where_subquery(&mut self, c: usize, subquery: usize, unit: Option<QueryExpressionId>) -> Option<()> {
        match class_of(self.contexts[c].ctx) {
            Class::Table => {
                let own = &mut self.contexts[c];
                let is_own = own.ctx == Ctx::Message || unit.is_some_and(|u| own.where_subquery_units.contains(&u));
                is_own.then(|| own.where_subqueries.push(subquery))
            }
            Class::Join => {
                if let Some(inner) = self.inner(c) {
                    return self.add_where_subquery(inner, subquery, unit);
                }
                let mut found = false;
                for t in self.contexts[c].join_tabs.clone() {
                    found |= self.add_where_subquery(t, subquery, unit).is_some();
                }
                if !found {
                    self.add_subquery(c, SubqueryList::OptimizedAway, subquery);
                }
                Some(())
            }
            _ => None,
        }
    }

    fn find_and_set_derived(&mut self, c: usize, subquery: usize) -> bool {
        match class_of(self.contexts[c].ctx) {
            Class::Table => {
                let id = self.id(subquery, false);
                let own = &mut self.contexts[c];
                let found = own.ctx == Ctx::Message || own.row.query_block_id == id;
                if found {
                    own.derived_from.push(subquery);
                }
                found
            }
            Class::Join => match self.inner(c) {
                Some(inner) => self.find_and_set_derived(inner, subquery),
                None => {
                    let tabs = self.contexts[c].join_tabs.clone();
                    tabs.into_iter().any(|t| self.find_and_set_derived(t, subquery))
                }
            },
            _ => false,
        }
    }

    /// `id`; with `hide` the tables do not write it themselves.
    fn id(&mut self, c: usize, hide: bool) -> u32 {
        let own = &mut self.contexts[c];
        let class = class_of(own.ctx);
        let is_table = class == Class::Table || own.ctx == Ctx::Materialization;
        let id = own.row.id.unwrap_or(0);
        if is_table {
            own.is_hidden_id |= hide;
        }
        match class {
            Class::Table | Class::SetOpResult => id,
            Class::Subquery => own.child.map_or(0, |child| self.id(child, hide)),
            Class::SetOp => {
                let specs = own.query_specs.clone();
                self.id_of(&specs, hide)
            }
            Class::Join => {
                if is_table && !hide {
                    return id;
                }
                let tabs = match own.sort.or(own.window) {
                    Some(inner) => vec![inner],
                    None => own.join_tabs.clone(),
                };
                let of_tabs = self.id_of(&tabs, hide);
                if is_table { id } else { of_tabs }
            }
        }
    }

    /// `get_id`
    fn id_of(&mut self, list: &[usize], hide: bool) -> u32 {
        if !hide {
            return list.first().map_or(0, |&c| self.id(c, false));
        }
        list.iter().fold(0, |_, &c| self.id(c, true))
    }

    /// `dependent` and `cacheable`
    fn dependent_and_cacheable(&self, c: usize) -> (bool, bool) {
        let own = &self.contexts[c];
        let of_row = (own.row.is_dependent, !own.row.is_uncacheable);
        let next = match class_of(own.ctx) {
            Class::Table | Class::SetOpResult => None,
            Class::Subquery if own.row.is_materialized_from_subquery => None,
            Class::Subquery => own.child,
            Class::SetOp => own.query_specs.first().copied(),
            Class::Join => self.inner(c).or(own.join_tabs.first().copied()),
        };
        next.map_or(of_row, |next| self.dependent_and_cacheable(next))
    }

    fn add_dependent_and_cacheable(&self, c: usize, json: &mut OptTrace) {
        let (dependent, cacheable) = self.dependent_and_cacheable(c);
        json.add("dependent", dependent);
        json.add("cacheable", cacheable);
    }

    /// `format`
    fn format(&mut self, c: usize, json: &mut OptTrace) {
        let name = self.contexts[c].name;
        if class_of(self.contexts[c].ctx) != Class::SetOpResult {
            return json.object(name, |json| self.format_body(c, json));
        }
        let order_by = self.contexts[c].lists[SubqueryList::OrderBy as usize].clone();
        let optimized_away = self.contexts[c].lists[SubqueryList::OptimizedAway as usize].clone();
        if order_by.is_empty() && optimized_away.is_empty() {
            return json.object(name, |json| self.format_body(c, json));
        }
        json.object(Some("ordering_operation"), |json| {
            json.add("using_filesort", !order_by.is_empty());
            json.object(name, |json| self.format_body(c, json));
            self.format_list(json, &order_by, "order_by_subqueries");
            self.format_list(json, &optimized_away, "optimized_away_subqueries");
        });
    }

    fn format_list(&mut self, json: &mut OptTrace, list: &[usize], name: &'static str) {
        if !list.is_empty() {
            json.array(Some(name), |json| list.iter().for_each(|&c| self.format(c, json)));
        }
    }

    /// `format_query_expression`
    fn format_query_expression(&mut self, c: usize, json: &mut OptTrace) {
        let own = own_list(self.contexts[c].ctx);
        for (i, name) in LIST_NAMES.into_iter().enumerate() {
            if own.is_none_or(|own| own as usize != i) {
                let list = self.contexts[c].lists[i].clone();
                self.format_list(json, &list, name);
            }
        }
    }

    fn format_body(&mut self, c: usize, json: &mut OptTrace) {
        let ctx = self.contexts[c].ctx;
        let flags = self.contexts[c].flags;
        match class_of(ctx) {
            Class::Subquery => self.format_subquery(c, json),
            Class::SetOp => {
                match self.contexts[c].setop_result {
                    Some(result) => self.format(result, json),
                    // As in MySQL it is a union's without regard to what it is.
                    None => json.object(Some("union_result"), |json| {
                        json.add(USING_TMP_TABLE, false);
                        self.format_specs(c, json);
                    }),
                }
                self.format_query_expression(c, json);
            }
            Class::SetOpResult => {
                json.add(USING_TMP_TABLE, true);
                self.format_table(c, json);
                if let Some(&message) = self.contexts[c].join_tabs.last() {
                    self.add_message(message, json);
                }
                let setop = self.contexts[c].parent.expect("it is the result of something");
                self.format_specs(setop, json);
            }
            Class::Table => self.format_table(c, json),
            Class::Join => match ctx {
                Ctx::Materialization => self.format_materialization(c, json),
                Ctx::DuplicatesWeedout => {
                    json.add(USING_TMP_TABLE, true);
                    self.format_nested_loop(c, json);
                }
                Ctx::Window => {
                    self.format_windows(c, json);
                    self.format_join(c, json);
                }
                Ctx::Join => self.format_join(c, json),
                _ => {
                    if flags.using_tmptable {
                        json.add(USING_TMP_TABLE, true);
                    }
                    if ctx != Ctx::BufferResult {
                        json.add("using_filesort", flags.using_filesort);
                    }
                    self.format_join(c, json);
                    self.format_own_list(c, json);
                }
            },
        }
    }

    fn format_own_list(&mut self, c: usize, json: &mut OptTrace) {
        if let Some(own) = own_list(self.contexts[c].ctx) {
            let list = self.contexts[c].lists[own as usize].clone();
            self.format_list(json, &list, LIST_NAMES[own as usize]);
        }
    }

    fn format_specs(&mut self, setop: usize, json: &mut OptTrace) {
        let specs = self.contexts[setop].query_specs.clone();
        json.array(Some("query_specifications"), |json| {
            specs.iter().for_each(|&c| self.format(c, json));
        });
    }

    fn add_message(&self, message: usize, json: &mut OptTrace) {
        json.add_text(Some("message"), self.contexts[message].row.message.unwrap_or_default());
    }

    /// `subquery_ctx::format_body`
    fn format_subquery(&mut self, c: usize, json: &mut OptTrace) {
        let Some(child) = self.contexts[c].child else {
            return;
        };
        let row = &self.contexts[c].row;
        let (clone_id, using_temporary) = (row.derived_clone_id, row.using_temporary);
        if self.contexts[c].ctx == Ctx::Derived {
            if clone_id != 0 {
                return json.object(Some("sharing_temporary_table_with"), |json| {
                    json.add("select_id", clone_id)
                });
            }
            json.add(USING_TMP_TABLE, true);
            self.add_dependent_and_cacheable(c, json);
            return self.format(child, json);
        }
        if !using_temporary {
            self.add_dependent_and_cacheable(c, json);
            return self.format(child, json);
        }
        json.object(Some("table"), |json| {
            let row = &self.contexts[c].row;
            add_lookup(row, json);
            json.object(Some("materialized_from_subquery"), |json| {
                json.add(USING_TMP_TABLE, true);
                self.add_dependent_and_cacheable(c, json);
                if self.contexts[child].name == Some(QUERY_BLOCK) {
                    self.format(child, json);
                } else {
                    json.object(Some(QUERY_BLOCK), |json| self.format(child, json));
                }
            });
        });
    }

    /// `table_base_ctx::format_body`
    fn format_table(&mut self, c: usize, json: &mut OptTrace) {
        let own = &self.contexts[c];
        let row = &own.row;
        let mod_type = match row.mod_type {
            ModType::None => None,
            ModType::Insert => Some("insert"),
            ModType::Update => Some("update"),
            ModType::Delete => Some("delete"),
            ModType::Replace => Some("replace"),
        };
        if let Some(mod_type) = mod_type {
            json.add(mod_type, true);
        }
        if let Some(id) = row.id.filter(|_| !own.is_hidden_id) {
            json.add("select_id", id);
        }
        if let Some(name) = &row.table_name {
            json.add_text(Some("table_name"), name);
        }
        add_strings(json, "partitions", &row.partitions);
        if let Some(join_type) = row.join_type {
            json.add_text(Some("access_type"), join_type);
        }
        add_strings(json, "possible_keys", &row.possible_keys);
        if let Some(key) = &row.key {
            json.add_text(Some("key"), key);
        }
        add_strings(json, "used_key_parts", &row.key_parts);
        if let Some(length) = &row.key_len {
            json.add_text(Some("key_length"), length);
        }
        add_strings(json, "ref", &row.reference);
        if let Some(rows) = row.rows {
            json.add("rows_examined_per_scan", rows);
        }
        if let Some(rows) = row.prefix_rows {
            json.add("rows_produced_per_join", rows);
        }
        if let Some(filtered) = row.filtered {
            json.add_text(Some("filtered"), format!("{filtered:.2}"));
        }
        format_extra(row, json);
        if let Some(read_cost) = row.read_cost {
            json.object(Some("cost_info"), |json| {
                json.add_text(Some("read_cost"), cost(read_cost));
                for (name, value) in [("eval_cost", row.cond_cost), ("prefix_cost", row.prefix_cost)] {
                    if let Some(value) = value {
                        json.add_text(Some(name), cost(value));
                    }
                }
                if let Some(size) = &row.data_size_query {
                    json.add_text(Some("data_read_per_join"), size);
                }
            });
        }
        add_strings(json, "used_columns", &row.used_columns);
        add_strings(json, "partial_update_columns", &row.partial_update_columns);
        if let Some(message) = row.message.filter(|_| own.ctx != Ctx::Message) {
            json.add_text(Some("message"), message);
        }
        if let Some(condition) = &row.attached_condition {
            json.add_text(Some("attached_condition"), condition);
        }
        if class_of(own.ctx) == Class::Table {
            self.format_where(c, json);
            self.format_derived(c, json);
        }
    }

    fn format_where(&mut self, c: usize, json: &mut OptTrace) {
        let list = self.contexts[c].where_subqueries.clone();
        self.format_list(json, &list, "attached_subqueries");
    }

    fn format_derived(&mut self, c: usize, json: &mut OptTrace) {
        match self.contexts[c].derived_from.clone()[..] {
            [] => {}
            [one] => self.format(one, json),
            ref all => json.array(Some("nested_loop"), |json| {
                for &c in all {
                    json.object(None, |json| self.format(c, json));
                }
            }),
        }
    }

    /// `join_ctx::format_body`
    fn format_join(&mut self, c: usize, json: &mut OptTrace) {
        let ctx = self.contexts[c].ctx;
        if ctx == Ctx::Join {
            let id = self.id(c, true);
            json.add("select_id", id);
        }
        format_extra(&self.contexts[c].row, json);
        if let Some(read_cost) = self.contexts[c].row.read_cost {
            let tag = if ctx == Ctx::Join { "query_cost" } else { "sort_cost" };
            json.object(Some("cost_info"), |json| json.add_text(Some(tag), cost(read_cost)));
        }
        let first = self.contexts[c].join_tabs.first().copied();
        match first.filter(|&t| is_insert(&self.contexts[t])) {
            Some(insert) => {
                self.format(insert, json);
                if self.contexts[c].sort.is_some() || self.contexts[c].join_tabs.len() > 1 {
                    json.object(Some("insert_from"), |json| self.format_body_inner(c, json));
                }
            }
            None => self.format_body_inner(c, json),
        }
        self.format_query_expression(c, json);
    }

    fn format_body_inner(&mut self, c: usize, json: &mut OptTrace) {
        if let Some(inner) = self.inner(c) {
            return self.format(inner, json);
        }
        match self.contexts[c].join_tabs.first().copied() {
            Some(message) if self.contexts[message].ctx == Ctx::Message => {
                self.add_message(message, json);
                if !self.contexts[message].derived_from.is_empty() {
                    self.format(message, json);
                } else {
                    self.format_where(message, json);
                }
            }
            _ => self.format_nested_loop(c, json),
        }
    }

    fn format_nested_loop(&mut self, c: usize, json: &mut OptTrace) {
        let tabs = self.contexts[c].join_tabs.clone();
        let is_first_insert = tabs.first().is_some_and(|&t| is_insert(&self.contexts[t]));
        match &tabs[usize::from(is_first_insert)..] {
            &[one] => self.format(one, json),
            all => json.array(Some("nested_loop"), |json| {
                for &t in all {
                    json.object(None, |json| self.format(t, json));
                }
            }),
        }
    }

    /// `materialize_ctx::format_body`
    fn format_materialization(&mut self, c: usize, json: &mut OptTrace) {
        let row = &self.contexts[c].row;
        add_lookup(row, json);
        format_extra(row, json);
        if let Some(condition) = &row.attached_condition {
            json.add_text(Some("attached_condition"), condition);
        }
        json.object(Some("materialized_from_subquery"), |json| {
            json.add(USING_TMP_TABLE, true);
            json.object(Some(QUERY_BLOCK), |json| self.format_nested_loop(c, json));
        });
    }

    /// `window_ctx::format_body`
    fn format_windows(&mut self, c: usize, json: &mut OptTrace) {
        let windows = &self.contexts[c].row.windows;
        json.array(Some("windows"), |json| {
            for w in windows {
                json.object(None, |json| {
                    json.add_text(Some("name"), &w.name);
                    if windows.len() > 1 {
                        match w.definition_position {
                            Some(at) => json.add("definition_position", at),
                            None => json.add_text(Some("definition_position"), "artificial_window"),
                        }
                        if w.is_last {
                            json.add("last_executed_window", true);
                        }
                    }
                    if w.uses_tmp_table {
                        json.add(USING_TMP_TABLE, true);
                    }
                    if !w.filesort_key.is_empty() {
                        json.add("using_filesort", true);
                        add_strings(json, "filesort_key", &w.filesort_key);
                    }
                    if let Some(optimized) = w.frame_buffer {
                        json.object(Some("frame_buffer"), |json| {
                            json.add(USING_TMP_TABLE, true);
                            if optimized {
                                json.add("optimized_frame_evaluation", true);
                            }
                        });
                    }
                    json.array(Some("functions"), |json| {
                        w.functions.iter().for_each(|f| json.add_text(None, f));
                    });
                });
            }
        });
    }
}

/// How a table that holds the rows of a subquery is read.
fn add_lookup(row: &QepRow, json: &mut OptTrace) {
    if let Some(name) = &row.table_name {
        json.add_text(Some("table_name"), name);
    }
    if let Some(join_type) = row.join_type {
        json.add_text(Some("access_type"), join_type);
    }
    if let Some(key) = &row.key {
        json.add_text(Some("key"), key);
    }
    if let Some(length) = &row.key_len {
        json.add_text(Some("key_length"), length);
    }
    // Where it is a subquery's, MySQL leaves out what the key is compared with.
    if !row.is_materialized_from_subquery {
        add_strings(json, "ref", &row.reference);
    }
    if let Some(rows) = row.rows {
        json.add("rows_examined_per_scan", rows);
    }
}
