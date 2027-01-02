// Copyright (c) 2020, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/join_optimizer/explain_access_path.cc, sql/join_optimizer/print_utils.cc, sql/sql_executor.cc (RefToString),
// sql/range_optimizer/range_optimizer.cc (append_range).

//! EXPLAIN FORMAT=TREE and FORMAT=JSON: the tree of access paths as a JSON object, and that object as text.

use crate::cost_model::{MATERIALIZE_ONE_ROW_COST, is_cacheable};
use crate::iterators::JoinKind;
use crate::range_optimizer::{GEOM_FLAG, NEAR_MAX, NEAR_MIN, NO_MAX_RANGE, NO_MIN_RANGE, QuickRange};
use crate::sql_opt_exec_shared::{IndexLookup, JoinType};
use crate::sql_optimizer::HA_POS_ERROR;
use crate::*;
use handler::{BLOB_FLAG, ItemResult, KeyPart};
use item::*;
use json::{JsonDom, JsonObject, JsonRef};
use session::Thd;
use std::collections::BTreeSet;

/// `ExplainChild`
struct Child<'a> {
    path: &'a AccessPath,
    description: String,
    /// The block whose JOIN it belongs to, if that is another one.
    join: Option<QueryBlockId>,
    obj: JsonObject,
}

impl<'a> Child<'a> {
    fn new(path: &'a AccessPath) -> Child<'a> {
        Child::described(path, "")
    }
    fn described(path: &'a AccessPath, description: &str) -> Child<'a> {
        Child {
            path,
            description: description.into(),
            join: None,
            obj: JsonObject::default(),
        }
    }
}

/// What the tree is made from. `ranges` need a session, to read the values of their keys.
pub struct ExplainPaths<'a> {
    pub lex: &'a Lex,
    pub items: &'a Items,
    pub tables: &'a mut OpenTables,
    pub thd: &'a mut Thd,
}

fn string(text: &str) -> JsonDom {
    JsonDom::String(text.as_bytes().into())
}

/// The first of 256 characters for private use, each of which stands for a byte of a text in another character set
const RAW_BYTE: u32 = 0x10_FF00;

/// A text that may hold bytes that are not UTF-8: [`raw_bytes`] gives them back.
pub(crate) fn text(name: &[u8]) -> String {
    let mut out = String::with_capacity(name.len());
    for chunk in name.utf8_chunks() {
        out += chunk.valid();
        let raw = chunk.invalid().iter();
        out.extend(raw.filter_map(|&b| char::from_u32(RAW_BYTE + u32::from(b))));
    }
    out
}

/// The bytes that a plan has in place of the characters of [`text`]
pub fn raw_bytes(plan: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(plan.len());
    for chunk in plan.utf8_chunks() {
        for c in chunk.valid().chars() {
            match u8::try_from((c as u32).wrapping_sub(RAW_BYTE)) {
                Ok(byte) => out.push(byte),
                Err(_) => out.extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes()),
            }
        }
        out.extend_from_slice(chunk.invalid());
    }
    out
}

/// `DecimalFormat`
fn decimal_format(d: f64, log_precision: i32) -> String {
    let first_digit = d.abs().log10().floor() as i32;
    let decimals = (-log_precision - first_digit).max(0);
    let mut buf = [0; 400];
    let (len, _) = mysys::dtoa::my_fcvt_no_trailing_zero(d, decimals, &mut buf);
    text(&buf[..len])
}

/// `EngineeringFormat`
fn engineering_format(d: f64) -> String {
    let exp = (d.abs().log10() / 3.0).floor() as i32 * 3;
    let mantissa = d / 10f64.powi(exp);
    if mantissa.abs() + 0.5 < 1000.0 {
        return format!("{}e{exp:+}", decimal_format(mantissa, -2));
    }
    format!("{}e{:+}", decimal_format(mantissa / 1000.0, -2), exp + 3)
}

/// `FormatNumberReadably`
fn format_number_readably(d: f64) -> String {
    if d.abs() < 1.0e-12 {
        return "0".into();
    }
    if d.abs() < 1.0e-3 || d.abs() > 1e6 - 0.5 {
        return engineering_format(d);
    }
    decimal_format(d, -2)
}

/// `JoinTypeToString`
fn join_type_text(kind: JoinKind) -> &'static str {
    match kind {
        JoinKind::Inner => "inner join",
        JoinKind::Outer => "left join",
        JoinKind::Anti => "antijoin",
        JoinKind::Semi => "semijoin",
    }
}

impl Resolver<'_> {
    /// Reads the columns of the tables that the optimizer found to be constant, since they are printed as values.
    pub fn collect_const_values(&mut self) -> Result<(), session::Reported> {
        let mut values = std::mem::take(&mut self.lex.const_values);
        for block in &self.lex.query_blocks {
            let Some(join) = &block.join else {
                continue;
            };
            for &tab in &join.best_ref[..join.const_tables.min(join.best_ref.len())] {
                let id = join.tabs[tab].table();
                let table = &self.tables[id];
                for (i, field) in table.share.fields.iter().enumerate() {
                    if !table.read_set.is_set(i as u32) {
                        continue;
                    }
                    let row = &table.record[0];
                    let value = if table.null_row || field.is_null(row) {
                        None
                    } else {
                        let mut value = SqlString::default();
                        field.val_str_into(self.thd, row, &mut value)?;
                        Some(value.as_bytes().to_vec())
                    };
                    values.insert((id, i as u16), value);
                }
            }
        }
        self.lex.const_values = values;
        Ok(())
    }
}

/// What the statement does with the rows of its query.
pub enum RowsChange {
    /// The table, and `Insert` or `Replace`.
    Insert(TableId, &'static str),
    /// Each table, and whether its rows are changed while the query runs.
    Update(Vec<(TableId, bool)>),
    Delete(Vec<(TableId, bool)>),
}

impl<'a> ExplainPaths<'a> {
    /// `ItemToString`
    fn item(&self, item: ItemId) -> String {
        self.item_as(item, 0)
    }

    fn item_as(&self, item: ItemId, flags: u32) -> String {
        let mut out = Vec::new();
        let query_type = QT_NO_DEFAULT_DB | QT_SUBSELECT_AS_ONLY_SELECT_NUMBER | flags;
        let mut p = Printer::new(self.items, self.thd, &mut out, query_type);
        p.quote_only_if_needed = true;
        self.lex.print_item(&mut p, item);
        text(&out)
    }

    fn alias(&self, table: TableId) -> String {
        let of_lex = self.lex.table_refs.get(table.0 as usize).map(|t| &*t.alias);
        match of_lex.filter(|a| !a.is_empty()) {
            Some(alias) => text(alias),
            None => "<temporary>".into(),
        }
    }

    fn column(&self, table: TableId, part: &KeyPart) -> String {
        self.field_name(table, part.field_index)
    }

    /// `get_field_name_or_expression`
    fn field_name(&self, table: TableId, index: u16) -> String {
        let field = &self.tables[table].share.fields[index as usize];
        match field
            .gcol_info
            .as_ref()
            .filter(|_| field.is_field_for_functional_index())
        {
            Some(gcol) => text(&gcol.expr),
            None => field.field_name.to_string(),
        }
    }

    fn is_covering(&self, table: TableId, key: u32) -> bool {
        self.lex[table].covering_keys >> key & 1 != 0
    }

    /// `AddTableInfoToObject`
    fn add_table_info(&self, obj: &mut JsonObject, table: TableId) {
        let open = &self.tables[table];
        let t = self.lex.table_refs.get(table.0 as usize);
        let alias = self.alias(table);
        match t.filter(|t| t.is_alias && t.is_base_table() && !t.internal_tmp_table) {
            Some(t) => {
                obj.add(*b"table_name", string(&text(&t.table_name)));
                obj.add(*b"alias", string(&alias));
            }
            None => obj.add(*b"table_name", string(&alias)),
        }
        let Some(t) = t else {
            return;
        };
        if t.is_base_table() && !t.db.is_empty() {
            obj.add(*b"schema_name", string(&text(&t.db)));
        }
        // The table of a materialized IN has no place in a list of tables, nor has one that only holds rows between two steps.
        let is_between_steps = t.table_name.is_empty() && t.set_operation.is_none();
        let is_unlisted = t.internal_tmp_table && (t.derived.is_some() || is_between_steps);
        if is_unlisted || open.read_set.is_empty() && open.write_set.is_empty() {
            return;
        }
        let used = |&i: &u16| open.read_set.is_set(i.into()) || open.write_set.is_set(i.into());
        let columns = (0..open.share.fields.len() as u16).filter(used);
        let columns = columns.map(|i| string(&self.field_name(table, i))).collect();
        obj.add(*b"used_columns", JsonDom::Array(columns));
    }

    /// The column of a lookup; an expression is printed like those of the query.
    fn lookup_column(&self, table: TableId, part: &KeyPart) -> String {
        let field = &self.tables[table].share.fields[part.field_index as usize];
        let hidden = field
            .gcol_info
            .as_ref()
            .filter(|_| field.is_field_for_functional_index());
        let Some(gcol) = hidden else {
            return self.column(table, part);
        };
        let mut out = Vec::new();
        let mut p = Printer::new(self.items, self.thd, &mut out, QT_ORDINARY);
        p.quote_only_if_needed = true;
        p.generator(&gcol.expr);
        text(&out)
    }

    /// `RefToString`
    fn lookup_text(&self, table: TableId, lookup: &IndexLookup, or_null: bool) -> String {
        let key = &self.tables[table].share.keys[lookup.key.expect("it looks a key up") as usize];
        if lookup.hash_table.is_some() {
            let items: Vec<_> = lookup.items.iter().map(|&i| self.item(i)).collect();
            return format!("{} = hash({})", self.column(table, &key.key_part[0]), items.join(", "));
        }
        let mut offset = 0;
        let mut parts = Vec::new();
        for (part, &item) in key.key_part.iter().zip(&lookup.items) {
            let is_null = or_null && lookup.null_ref_key == Some(offset);
            let or_null = if is_null { " or NULL" } else { "" };
            parts.push(format!(
                "{} = {}{or_null}",
                self.lookup_column(table, part),
                self.item(item)
            ));
            offset += u32::from(part.store_length);
        }
        parts.join(", ")
    }

    /// `SetIndexInfoInObject`
    fn index_info(
        &self,
        obj: &mut JsonObject,
        (table, key, used_parts, pushed): (TableId, u32, usize, Option<ItemId>),
        (json_type, prefix, access): (&str, &str, &str),
        lookup: Option<(&IndexLookup, bool)>,
        ranges: Option<(String, Vec<JsonDom>)>,
        reverse: bool,
    ) -> String {
        let info = &self.tables[table].share.keys[key as usize];
        let covering = self.is_covering(table, key);
        let condition = lookup.map(|(l, or_null)| self.lookup_text(table, l, or_null));
        let pushed = pushed.map(|c| self.item(c));
        let index = match (prefix.is_empty(), covering) {
            (true, true) => "Covering index".to_string(),
            (true, false) => "Index".into(),
            (false, true) => format!("{prefix} covering index"),
            (false, false) => format!("{prefix} index"),
        };
        let mut text = format!("{index} {access} on {} using {}", self.alias(table), info.name);
        obj.add(*b"access_type", string("index"));
        obj.add(*b"index_access_type", string(json_type));
        obj.add(*b"covering", JsonDom::Boolean(covering));
        self.add_table_info(obj, table);
        obj.add(*b"index_name", string(&info.name));
        if let Some(condition) = condition.filter(|c| !c.is_empty()) {
            text += &format!(" ({condition})");
            obj.add(*b"lookup_condition", string(&condition));
        }
        if let Some((ranges, list)) = ranges {
            if !ranges.is_empty() {
                text += &format!(" over {ranges}");
            }
            obj.add(*b"ranges", JsonDom::Array(list));
        }
        if reverse {
            text += " (reverse)";
            obj.add(*b"reverse", JsonDom::Boolean(true));
        }
        if let Some(pushed) = pushed {
            text += &format!(", with index condition: {pushed}");
            obj.add(*b"pushed_index_condition", string(&pushed));
        }
        let parts = &info.key_part[..used_parts.min(info.key_part.len())];
        if !parts.is_empty() {
            let columns = parts.iter().map(|p| string(&self.column(table, p))).collect();
            obj.add(*b"key_columns", JsonDom::Array(columns));
            if let Some((lookup, _)) = lookup {
                let names = lookup.items.iter().zip(0..parts.len());
                let names = names.map(|(&item, i)| string(&lookup.reference(self.items, item, i)));
                obj.add(*b"lookup_references", JsonDom::Array(names.collect()));
            }
        }
        text
    }

    /// `print_key_value`
    fn key_value(&mut self, table: TableId, part: &KeyPart, mut key: &[u8], out: &mut Vec<u8>) {
        let share = self.tables[table].share.clone();
        let whole = &share.fields[part.field_index as usize];
        let field = part.prefix_field.as_deref().unwrap_or(whole);
        if field.flags & BLOB_FLAG != 0 {
            let is_null = field.is_nullable() && key[0] != 0;
            out.extend_from_slice(match field.kind {
                _ if is_null => b"NULL",
                handler::FieldKind::Geometry { .. } => &b"unprintable_geometry_value"[..],
                _ => b"unprintable_blob_value",
            });
            return;
        }
        let mut length = usize::from(part.store_length);
        if field.is_nullable() {
            if key[0] != 0 {
                out.extend_from_slice(b"NULL");
                return;
            }
            (key, length) = (&key[1..], length - 1);
        }
        let is_string = field.result_type() == ItemResult::String;
        if is_string && std::ptr::eq(field.charset, my_charset_bin) {
            out.extend_from_slice(b"0x");
            key[..length]
                .iter()
                .for_each(|b| out.extend(format!("{b:02x}").bytes()));
            return;
        }
        let mut row = share.new_record();
        field.set_notnull(&mut row);
        field.set_key_image(self.thd, &mut row, key, part.length.into());
        if matches!(
            field.kind,
            handler::FieldKind::Bit { .. } | handler::FieldKind::BitAsChar
        ) {
            let value = field.val_int(self.thd, &row).unwrap_or(0) as u64;
            out.extend(format!("0x{value:x}").bytes());
            return;
        }
        let mut value = SqlString::default();
        if field.val_str_into(self.thd, &row, &mut value).is_err() {
            return;
        }
        if !is_string {
            out.extend_from_slice(value.as_bytes());
            return;
        }
        out.push(b'\'');
        for &c in value.as_bytes() {
            let escaped = match c {
                0 => b'0',
                b'\n' => b'n',
                b'\r' => b'r',
                0x1a => b'Z',
                b'\\' | b'\'' | b'"' => c,
                _ => {
                    out.push(c);
                    continue;
                }
            };
            out.extend([b'\\', escaped]);
        }
        out.push(b'\'');
    }

    /// `append_range`
    fn append_range(
        &mut self,
        table: TableId,
        part: &KeyPart,
        (min, max): (&[u8], &[u8]),
        flag: u32,
        out: &mut Vec<u8>,
    ) {
        if !out.is_empty() {
            out.extend_from_slice(b" AND ");
        }
        let share = self.tables[table].share.clone();
        let field = &share.fields[part.field_index as usize];
        let name = self.column(table, part);
        if flag & GEOM_FLAG != 0 {
            // How the rectangles lie to each other is not told.
            out.extend(format!("{name} ").bytes());
            return self.key_value(table, part, min, out);
        }
        let length = usize::from(part.store_length);
        let is_equality = || field.is_nullable() && min[0] != 0 && max[0] != 0 || min[..length] == max[..length];
        if flag & (NO_MIN_RANGE | NO_MAX_RANGE | NEAR_MIN | NEAR_MAX) == 0 && is_equality() {
            out.extend(format!("{name} = ").bytes());
            return self.key_value(table, part, min, out);
        }
        if flag & NO_MIN_RANGE == 0 {
            self.key_value(table, part, min, out);
            out.extend_from_slice(if flag & NEAR_MIN != 0 { b" < " } else { b" <= " });
        }
        out.extend(name.bytes());
        if flag & NO_MAX_RANGE == 0 {
            out.extend_from_slice(if flag & NEAR_MAX != 0 { b" < " } else { b" <= " });
            self.key_value(table, part, max, out);
        }
    }

    /// `append_range_to_string`
    fn range_text(&mut self, table: TableId, parts: &[KeyPart], range: &QuickRange) -> Vec<u8> {
        let mut out = Vec::new();
        let (mut min, mut max) = (&range.min_key[..], &range.max_key[..]);
        let both = range.min_keypart_map | range.max_keypart_map;
        for (i, part) in parts.iter().enumerate().filter(|(i, _)| both >> i & 1 != 0) {
            let mut flag = range.flag;
            if range.min_keypart_map >> i & 1 == 0 {
                flag |= NO_MIN_RANGE;
            }
            if range.max_keypart_map >> i & 1 == 0 {
                flag |= NO_MAX_RANGE;
            }
            if both >> (i + 1) != 0 {
                flag &= !(NEAR_MIN | NEAR_MAX);
            }
            self.append_range(table, part, (min, max), flag, &mut out);
            min = &min[usize::from(part.store_length).min(min.len())..];
            max = &max[usize::from(part.store_length).min(max.len())..];
        }
        out
    }

    /// `PrintRanges`: all of them for the list; the first two and how many more for the text, if there are more than three.
    pub(crate) fn ranges(&mut self, table: TableId, parts: &[KeyPart], ranges: &[QuickRange]) -> (String, JsonDom) {
        let (mut all, mut shortened) = (String::new(), None);
        for (i, range) in ranges.iter().enumerate() {
            if i == 2 && ranges.len() > 3 {
                shortened = Some(format!("{all} OR ({} more)", ranges.len() - 2));
            }
            if i > 0 {
                all += " OR ";
            }
            let one = self.range_text(table, parts, range);
            all += &format!("({})", text(&one));
        }
        let list = string(&all);
        (shortened.unwrap_or(all), list)
    }

    /// `AddSubqueryPaths`
    fn add_subqueries(&self, item: ItemId, source: &str, children: &mut Vec<Child<'a>>) {
        let lex = self.lex;
        self.items.walk(item, Walk::Postfix, &mut |items, id| {
            let ItemKind::Subselect(s) = &items[id].kind else {
                return false;
            };
            let Some(path) = lex[s.query]
                .materialized_path
                .as_deref()
                .or(lex[s.query].root_access_path.as_ref())
            else {
                return false;
            };
            if children.iter().any(|c| std::ptr::eq(c.path, path)) {
                return false;
            }
            let block = lex[s.query].query_blocks[0];
            let dependent = lex[block].uncacheable & UNCACHEABLE_DEPENDENT != 0;
            let cacheable = is_cacheable(lex, block);
            let how = match (dependent, cacheable) {
                (true, _) => "dependent",
                (false, false) => "uncacheable",
                (false, true) => "run only once",
            };
            let number = lex[block].select_number;
            let mut child = Child::described(path, &format!("Select #{number} (subquery in {source}; {how})"));
            child.obj.add(*b"subquery", JsonDom::Boolean(true));
            child.obj.add(*b"subquery_location", string(source));
            if dependent {
                child.obj.add(*b"dependent", JsonDom::Boolean(true));
            }
            if cacheable {
                child.obj.add(*b"cacheable", JsonDom::Boolean(true));
            }
            child.join = Some(block);
            children.push(child);
            false
        });
    }

    /// `GetAccessPathsFromSelectList`
    fn paths_of_select_list(&self, join: Option<QueryBlockId>) -> Vec<Child<'a>> {
        let mut children = Vec::new();
        let Some(block) = join else {
            return children;
        };
        let b = &self.lex[block];
        if self.lex.sql_command != session::Sqlcom::Select && self.lex.outer_query_block(block).is_none() {
            return children;
        }
        let Some(join) = &b.join else {
            return children;
        };
        let visible = join.fields.iter().filter(|&&f| !self.items[f].base.hidden);
        let hidden = join.fields.iter().filter(|&&f| self.items[f].base.hidden);
        for &item in visible.chain(hidden) {
            self.add_subqueries(item, "projection", &mut children);
        }
        children
    }

    /// `ExplainMaterializeAccessPath`: the text, and whether the plan that fills the table is shown here.
    fn materialize(&self, m: &'a MaterializePath, obj: &mut JsonObject, children: &mut Vec<Child<'a>>) -> String {
        let open = &self.tables[m.table];
        let cte = m.cte.map(|(c, e)| &self.lex.with_clauses[c as usize].list[e as usize]);
        let explain_cte_now = cte.is_some_and(|c| c.tmp_tables.first().is_none_or(|&t| t == m.table));
        let is_set_operation = m.operands.len() > 1;
        // `MaterializeIsDoingDeduplication`
        let deduplicates = open.hash_field.is_some()
            || open.share.keys.iter().any(|k| k.flags & handler::HA_NOSAME != 0) && !open.share.keys.is_empty();
        let flag = |obj: &mut JsonObject, name: &str| obj.add(name.as_bytes(), JsonDom::Boolean(true));
        let mut what;
        if let Some(cte) = cte {
            flag(obj, "cte");
            let name = text(&cte.name);
            if cte.recursive {
                flag(obj, "recursive");
                what = format!("Materialize recursive CTE {name}");
            } else {
                what = match is_set_operation {
                    true => format!("Materialize union CTE {name}"),
                    false => format!("Materialize CTE {name}"),
                };
                if is_set_operation {
                    flag(obj, "union");
                }
                if cte.tmp_tables.len() > 1 {
                    what += " if needed";
                    if !explain_cte_now {
                        what += " (query plan printed elsewhere)";
                    }
                }
            }
        } else if is_set_operation {
            let name;
            (what, name) = match open.set_op {
                None if deduplicates => ("Union materialize".to_string(), "union"),
                None => ("Union all materialize".into(), "union"),
                Some(op) => {
                    let all = if op.last_operation_is_distinct { "" } else { " all" };
                    let (operation, name) = match op.is_except {
                        true => ("Except", "except"),
                        false => ("Intersect", "intersect"),
                    };
                    (format!("{operation}{all} materialize"), name)
                }
            };
            flag(obj, name);
        } else if m.rematerialize {
            flag(obj, "temp_table");
            what = "Temporary table".into();
        } else {
            what = "Materialize".into();
        }
        let is_distinct = match open.set_op {
            None => deduplicates,
            Some(op) => op.last_operation_is_distinct,
        };
        if is_distinct {
            flag(obj, "deduplication");
            what += " with deduplication";
        }
        if !m.invalidators.is_empty() {
            what += &format!(" (invalidate on row from {})", m.invalidator_names.join("; "));
            let names = m.invalidator_names.iter().map(|n| string(n)).collect();
            obj.add(*b"cache_invalidators", JsonDom::Array(names));
        }
        if cte.is_some() && !explain_cte_now {
            return what;
        }
        let heading = match m.limit_rows {
            HA_POS_ERROR => String::new(),
            n if deduplicates => format!("Limit table size: {n} unique row(s)"),
            n => format!("Limit table size: {n} row(s)"),
        };
        for o in &m.operands {
            let mut parts: Vec<String> = [heading.clone()].into_iter().filter(|h| !h.is_empty()).collect();
            let mut add = |what: &str| {
                let rest = &what[1..];
                let first = what[..1].to_string();
                let first = if parts.is_empty() { first } else { first.to_lowercase() };
                parts.push(format!("{first}{rest}"));
            };
            if o.disable_deduplication_by_hash_field {
                add("Disable deduplication");
            }
            let of_except = open
                .set_op
                .is_some_and(|op| op.is_except && op.last_operation_is_distinct);
            if of_except && o.operand_idx > 0 && o.operand_idx < o.first_distinct {
                add("Disable deduplication");
            }
            if o.is_recursive_reference {
                add("Repeat until convergence");
            }
            let mut child = Child::described(&o.path, &parts.join(", "));
            child.join = Some(o.block);
            children.push(child);
        }
        what
    }

    /// `ColumnNameCollector`
    fn column_names(&self, conditions: &[ItemId]) -> JsonDom {
        let mut names = BTreeSet::new();
        for &cond in conditions {
            self.items.walk(cond, Walk::Prefix, &mut |items, id| {
                if let ItemKind::Field(_) = items[id].kind {
                    let mut out = Vec::new();
                    let mut p = Printer::new(items, self.thd, &mut out, QT_ORDINARY);
                    p.quote_only_if_needed = true;
                    self.lex.print_item(&mut p, id);
                    names.insert(text(&out));
                }
                false
            });
        }
        JsonDom::Array(names.iter().map(|n| string(n)).collect())
    }

    /// `AddPathCosts`. `materialized`: the path that fills the table this one reads, whose costs are shown with both.
    fn add_costs(&self, path: &AccessPath, materialized: Option<&AccessPath>, obj: &mut JsonObject) {
        let shared = matches!(
            path.kind,
            AccessPathKind::Materialize(_) | AccessPathKind::TemptableAggregate(_)
        );
        let (cost, init_cost) = match materialized {
            Some(m) => (m.cost, m.init_cost),
            None if shared => (path.init_cost, path.init_cost),
            None => (path.cost.max(0.0), path.init_cost),
        };
        if path.num_output_rows >= 0.0 {
            if init_cost >= 0.0 {
                // `FirstRowCost`
                let first = match path.num_output_rows {
                    rows if rows <= 1.0 => cost,
                    rows => init_cost + (cost - init_cost) / rows,
                };
                obj.add(*b"estimated_first_row_cost", JsonDom::Double(first));
            }
            let rows = match &path.kind {
                AccessPathKind::Materialize(m) => m.subquery_rows,
                _ => path.num_output_rows,
            };
            obj.add(*b"estimated_total_cost", JsonDom::Double(cost));
            obj.add(*b"estimated_rows", JsonDom::Double(rows));
        }
        if self.lex.is_explain_analyze {
            match path.profile.get().filter(|p| p.init_calls.get() != 0) {
                Some(p) => {
                    let loops = p.init_calls.get() as f64;
                    obj.add(*b"actual_first_row_ms", JsonDom::Double(p.first_row_ms() / loops));
                    obj.add(*b"actual_last_row_ms", JsonDom::Double(p.last_row_ms() / loops));
                    obj.add(*b"actual_rows", JsonDom::Double(p.rows.get() as f64 / loops));
                    obj.add(*b"actual_loops", JsonDom::Int(p.init_calls.get() as i64));
                }
                None => {
                    for name in [
                        "actual_first_row_ms",
                        "actual_last_row_ms",
                        "actual_rows",
                        "actual_loops",
                    ] {
                        obj.add(name.as_bytes(), JsonDom::Null);
                    }
                }
            }
        }
    }

    /// A range of an index merge.
    fn merged_child<'p>(&self, table: TableId, child: &'p AccessPath) -> Child<'p> {
        let table = &self.tables[table];
        match table.file.primary_key_is_clustered() && child.range().index == table.share.primary_key {
            true => Child::described(child, "Clustered primary key (scanned separately)"),
            false => Child::new(child),
        }
    }

    /// `SetObjectMembers`: gives the path that reads the table, where this one only fills it.
    fn members(
        &mut self,
        path: &'a AccessPath,
        join: Option<QueryBlockId>,
        obj: &mut JsonObject,
        children: &mut Vec<Child<'a>>,
    ) -> Option<&'a AccessPath> {
        let mut table_path = None;
        let access = |obj: &mut JsonObject, name: &str| obj.add(*b"access_type", string(name));
        let description = match &path.kind {
            AccessPathKind::IndexMerge(merge) => {
                access(obj, "index_merge");
                children.extend(merge.children.iter().map(|child| self.merged_child(merge.table, child)));
                "Sort-deduplicate by row ID".to_owned()
            }
            AccessPathKind::RowIdIntersection(merge) => {
                access(obj, "rowid_intersection");
                children.extend(merge.children.iter().chain(&merge.cpk_child).map(Child::new));
                "Intersect rows sorted by row ID".to_owned()
            }
            AccessPathKind::RowIdUnion(merge) => {
                access(obj, "rowid_union");
                children.extend(merge.children.iter().map(Child::new));
                "Deduplicate rows sorted by row ID".to_owned()
            }
            AccessPathKind::DynamicIndexRangeScan { table, .. } => {
                self.add_table_info(obj, *table);
                access(obj, "index");
                obj.add(*b"index_access_type", string("dynamic_index_range_scan"));
                let name = self.alias(*table);
                format!("Index range scan on {name} (re-planned for each iteration)")
            }
            AccessPathKind::TableScan { table } => {
                self.add_table_info(obj, *table);
                access(obj, "table");
                format!("Table scan on {}", self.alias(*table))
            }
            AccessPathKind::IndexScan {
                table, idx, reverse, ..
            } => {
                let what = ("index_scan", "", "scan");
                self.index_info(obj, (*table, *idx, 0, None), what, None, None, *reverse)
            }
            AccessPathKind::IndexRangeScan(scan) => {
                let share = self.tables[scan.table].share.clone();
                let parts = &share.keys[scan.index as usize].key_part;
                let (ranges, list) = self.ranges(scan.table, parts, &scan.ranges);
                let access = match scan.shows_mrr() {
                    true => "range scan (Multi-Range Read)",
                    false => "range scan",
                };
                if scan.shows_mrr() {
                    obj.add(*b"multi_range_read", JsonDom::Boolean(true));
                }
                self.index_info(
                    obj,
                    (
                        scan.table,
                        scan.index,
                        scan.num_used_key_parts as usize,
                        scan.index_condition,
                    ),
                    ("index_range_scan", "", access),
                    None,
                    Some((ranges, vec![list])),
                    scan.reverse,
                )
            }
            AccessPathKind::IndexSkipScan(scan) => {
                let share = self.tables[scan.table].share.clone();
                let parts = &share.keys[scan.index as usize].key_part;
                let (mut shown, mut list) = (String::new(), Vec::new());
                for (part, values) in parts.iter().zip(&scan.eq_prefixes) {
                    let name = self.column(scan.table, part);
                    let mut value = |value: &[u8]| {
                        let mut out = Vec::new();
                        self.key_value(scan.table, part, value, &mut out);
                        text(&out)
                    };
                    let (all, mut short) = match &values[..] {
                        [one] => (format!("{name} = {}", value(one)), None),
                        _ => {
                            let all: Vec<_> = values.iter().map(|v| value(v)).collect();
                            let short = (all.len() > 3)
                                .then(|| format!("{name} IN ({}, {}, ({} more))", all[0], all[1], all.len() - 2));
                            (format!("{name} IN ({})", all.join(", ")), short)
                        }
                    };
                    list.push(string(&all));
                    shown += &short.take().unwrap_or(all);
                    shown += ", ";
                }
                let (range, part) = (&scan.range, &parts[scan.num_used_key_parts as usize - 1]);
                let mut out = Vec::new();
                self.append_range(scan.table, part, (&range.min_key, &range.max_key), range.flag, &mut out);
                let out = text(&out);
                list.push(string(&out));
                shown += &out;
                self.index_info(
                    obj,
                    (scan.table, scan.index, scan.num_used_key_parts as usize, None),
                    ("index_skip_scan", "", "skip scan"),
                    None,
                    Some((shown, list)),
                    false,
                )
            }
            AccessPathKind::GroupIndexSkipScan(scan) => {
                let share = self.tables[scan.table].share.clone();
                let parts = &share.keys[scan.index as usize].key_part;
                let (mut text, mut list) = (String::new(), Vec::new());
                // `single_part_only`: the keys of these ranges have no other part than that of MIN and MAX.
                let mut of_arg = scan.min_max_ranges.clone();
                for range in &mut of_arg {
                    (range.min_keypart_map, range.max_keypart_map) = (1, 1);
                }
                let arg_part = scan.min_max_arg_part.map_or(&[][..], |p| &parts[p..=p]);
                for (parts, ranges) in [(&parts[..], &scan.prefix_ranges), (arg_part, &of_arg)] {
                    if ranges.is_empty() {
                        continue;
                    }
                    let (more, all) = self.ranges(scan.table, parts, ranges);
                    text += if text.is_empty() { "" } else { ", " };
                    text += &more;
                    list.push(all);
                }
                let access = match scan.min_max_arg_part {
                    Some(_) => "skip scan for grouping",
                    None => "skip scan for deduplication",
                };
                self.index_info(
                    obj,
                    (scan.table, scan.index, scan.num_used_key_parts as usize, None),
                    ("group_index_skip_scan", "", access),
                    None,
                    Some((text, list)),
                    false,
                )
            }
            AccessPathKind::IndexLookup {
                table,
                lookup,
                join_type,
                reverse,
                ..
            } => {
                let prefix = if *join_type == JoinType::EqRef {
                    "Single-row"
                } else {
                    ""
                };
                let or_null = *join_type == JoinType::RefOrNull;
                let key = lookup.key.expect("it looks a key up");
                self.index_info(
                    obj,
                    (*table, key, lookup.key_parts as usize, lookup.index_condition),
                    ("index_lookup", prefix, "lookup"),
                    Some((lookup, or_null)),
                    None,
                    *reverse,
                )
            }
            AccessPathKind::Mrr { table, lookup, .. } => {
                let key = lookup.key.expect("it looks keys up");
                let what = self.index_info(
                    obj,
                    (*table, key, lookup.key_parts as usize, lookup.index_condition),
                    ("multi_range_read", "Multi-range", "lookup"),
                    Some((lookup, false)),
                    None,
                    false,
                );
                obj.add(*b"multi_range_read", JsonDom::Boolean(true));
                what
            }
            AccessPathKind::BkaJoin(b) => {
                let kind_text = join_type_text(b.kind);
                access(obj, "join");
                obj.add(*b"join_type", string(kind_text));
                obj.add(*b"join_algorithm", string("batch_key_access"));
                children.extend([Child::described(&b.outer, "Batch input rows"), Child::new(&b.inner)]);
                format!("Batched key access {kind_text}")
            }
            AccessPathKind::FullTextSearch { table, lookup, .. } => self.index_info(
                obj,
                (
                    *table,
                    lookup.key.expect("it has an index"),
                    lookup.key_parts as usize,
                    None,
                ),
                ("full_text_search", "Full-text", "search"),
                Some((lookup, false)),
                None,
                false,
            ),
            AccessPathKind::Alternative {
                child,
                table_scan,
                guards,
                ..
            } => {
                let AccessPathKind::IndexLookup { table, lookup, .. } = &child.kind else {
                    unreachable!("it is one of a lookup");
                };
                let key = &self.tables[*table].share.keys[lookup.key.expect("it has parts") as usize];
                let named = lookup.cond_guards.iter().enumerate().filter(|(_, g)| g.is_some());
                let names: Vec<String> = named
                    .map(|(i, _)| self.field_name(*table, key.key_part[i].field_index))
                    .collect();
                let names = match guards.len() {
                    1 => names.join(", "),
                    _ => format!(" any of ({})", names.join(", ")),
                };
                obj.add(*b"access_type", string("alternative_plans_for_in_subquery"));
                children.push(Child::new(child));
                children.push(Child::new(table_scan));
                format!("Alternative plans for IN subquery: Index lookup unless {names} IS NULL")
            }
            AccessPathKind::ConstTable { table, .. } => {
                access(obj, "constant_row");
                self.add_table_info(obj, *table);
                format!("Constant row from {}", self.alias(*table))
            }
            AccessPathKind::FollowTail { table, .. } => {
                access(obj, "scan_new_records");
                self.add_table_info(obj, *table);
                format!("Scan new records on {}", self.alias(*table))
            }
            AccessPathKind::TableValueConstructor { .. } | AccessPathKind::FakeSingleRow => {
                access(obj, "rows_fetched_before_execution");
                "Rows fetched before execution".into()
            }
            AccessPathKind::ZeroRows { cause, .. } => {
                access(obj, "zero_rows");
                obj.add(*b"zero_rows_cause", string(cause));
                format!("Zero rows ({cause})")
            }
            AccessPathKind::ZeroRowsAggregated { cause } => {
                access(obj, "zero_rows_aggregated");
                obj.add(*b"zero_rows_cause", string(cause));
                format!("Zero input rows ({cause}), aggregated into one output row")
            }
            AccessPathKind::NestedLoopJoin { outer, inner, kind } => {
                let kind_text = join_type_text(*kind);
                access(obj, "join");
                obj.add(*b"join_type", string(kind_text));
                obj.add(*b"join_algorithm", string("nested_loop"));
                let mut what = format!("Nested loop {kind_text}");
                if *kind == JoinKind::Semi {
                    what += " (FirstMatch)";
                    obj.add(*b"semijoin_strategy", string("firstmatch"));
                }
                if matches!(outer.kind, AccessPathKind::RemoveDuplicatesOnIndex { inner: None, .. }) {
                    what += " (LooseScan)";
                    obj.add(*b"semijoin_strategy", string("loosescan"));
                }
                children.extend([Child::new(outer), Child::new(inner)]);
                what
            }
            AccessPathKind::HashJoin {
                outer,
                inner,
                kind,
                equalities,
                extra_conditions,
            } => {
                let mut what = match kind {
                    JoinKind::Inner => "Inner hash join",
                    JoinKind::Outer => "Left hash join",
                    JoinKind::Anti => "Hash antijoin",
                    JoinKind::Semi => "Hash semijoin (FirstMatch)",
                }
                .to_string();
                if *kind == JoinKind::Semi {
                    obj.add(*b"semijoin_strategy", string("firstmatch"));
                }
                let first_match =
                    matches!(&inner.kind, AccessPathKind::LimitOffset { limit: 1, .. }) && *kind != JoinKind::Semi;
                if matches!(inner.kind, AccessPathKind::RemoveDuplicatesOnIndex { inner: None, .. })
                    && *kind != JoinKind::Semi
                {
                    what += " (LooseScan)";
                    obj.add(*b"semijoin_strategy", string("loosescan"));
                }
                let mut hash_condition = Vec::new();
                if equalities.is_empty() && first_match {
                    what += " (FirstMatch)";
                    obj.add(*b"semijoin_strategy", string("firstmatch"));
                } else if equalities.is_empty() {
                    what += " (no condition)";
                }
                for (i, c) in equalities.iter().enumerate() {
                    let mut condition = self.item(c.condition);
                    if !c.store_full_sort_key {
                        let args = self.items.children(c.condition);
                        let (left, right) = (self.item(args[0]), self.item(args[1]));
                        condition = format!("(<hash>({left})=<hash>({right}))");
                    }
                    what += if i > 0 { ", " } else { " " };
                    what += &condition;
                    hash_condition.push(string(&condition));
                }
                obj.add(*b"hash_condition", JsonDom::Array(hash_condition));
                if !extra_conditions.is_empty() {
                    let texts: Vec<_> = extra_conditions.iter().map(|&c| self.item(c)).collect();
                    what += &format!(", extra conditions: {}", texts.join(" and "));
                    let list = texts.iter().map(|t| string(t)).collect();
                    obj.add(*b"extra_condition", JsonDom::Array(list));
                }
                access(obj, "join");
                obj.add(*b"join_type", string(join_type_text(*kind)));
                obj.add(*b"join_algorithm", string("hash"));
                children.extend([Child::new(outer), Child::described(inner, "Hash")]);
                let mut all: Vec<ItemId> = equalities.iter().map(|e| e.condition).collect();
                for &cond in &all {
                    self.add_subqueries(cond, "condition", children);
                }
                for &cond in extra_conditions {
                    self.add_subqueries(cond, "extra conditions", children);
                    all.push(cond);
                }
                obj.add(*b"join_columns", self.column_names(&all));
                what
            }
            AccessPathKind::Filter { child, condition } => {
                let filter = self.item(*condition);
                access(obj, "filter");
                obj.add(*b"condition", string(&filter));
                children.push(Child::new(child));
                self.add_subqueries(*condition, "condition", children);
                obj.add(*b"filter_columns", self.column_names(&[*condition]));
                format!("Filter: {filter}")
            }
            AccessPathKind::Sort { child, filesort } => {
                access(obj, "sort");
                let by_rowid = !filesort.using_addon_fields(self.items, self.tables);
                let mut what = if by_rowid { "Sort row IDs" } else { "Sort" }.to_string();
                if by_rowid {
                    obj.add(*b"row_ids", JsonDom::Boolean(true));
                }
                if filesort.remove_duplicates {
                    what += " with duplicate removal";
                    obj.add(*b"duplicate_removal", JsonDom::Boolean(true));
                }
                let of_rollup =
                    self.lex.query_blocks.iter().any(|b| {
                        b.olap == OlapType::Rollup && filesort.tables.iter().any(|t| b.leaf_tables.contains(t))
                    });
                let field = |f: &SortField| {
                    let id = *self.lex.expressions_of_gc_items.get(&f.item).unwrap_or(&f.item);
                    let item = &self.items[id];
                    let mut name = match &item.base.item_name.name {
                        Some(name)
                            if of_rollup
                                || !matches!(&item.kind, ItemKind::Field(f)
                                if f.ident.table_name.as_ref().is_some_and(|t| !t.is_empty())) =>
                        {
                            text(name)
                        }
                        _ => self.item(id),
                    };
                    if f.reverse {
                        name += " DESC";
                    }
                    name
                };
                let fields: Vec<_> = filesort.order.iter().map(field).collect();
                what += &format!(": {}", fields.join(", "));
                obj.add(
                    *b"sort_fields",
                    JsonDom::Array(fields.iter().map(|f| string(f)).collect()),
                );
                if filesort.limit != HA_POS_ERROR {
                    obj.add(*b"per_chunk_limit", JsonDom::Int(filesort.limit as i64));
                    what += &format!(", limit input to {} row(s) per chunk", filesort.limit);
                }
                children.push(Child::new(child));
                what
            }
            AccessPathKind::Aggregate(a) => {
                access(obj, "aggregate");
                let block = join.expect("it belongs to a block");
                let j = self.lex[block].join.as_ref().expect("it was optimized");
                let sums: Vec<_> = a
                    .sum_funcs
                    .iter()
                    .map(|&s| self.item_as(s, QT_HIDE_ROLLUP_FUNCTIONS))
                    .collect();
                let what = if j.grouped || j.group_optimized_away {
                    obj.add(*b"group_by", JsonDom::Boolean(true));
                    if sums.is_empty() {
                        "Group (no aggregates)"
                    } else if self.lex[block].olap == OlapType::Rollup {
                        obj.add(*b"rollup", JsonDom::Boolean(true));
                        "Group aggregate with rollup: "
                    } else {
                        "Group aggregate: "
                    }
                } else {
                    "Aggregate: "
                };
                obj.add(*b"functions", JsonDom::Array(sums.iter().map(|s| string(s)).collect()));
                children.push(Child::new(&a.child));
                format!("{what}{}", sums.join(", "))
            }
            AccessPathKind::RemoveDuplicatesOnIndex {
                child,
                inner,
                table,
                key,
                ..
            } => {
                let name = self.tables[*table].share.keys[*key as usize].name.clone();
                children.push(Child::new(child));
                match inner {
                    Some(inner) => {
                        obj.add(*b"semijoin_strategy", string("firstmatch_with_loosescan"));
                        children.push(Child::new(inner));
                        format!("Nested loop semijoin (FirstMatch) with duplicate removal (LooseScan) on {name}")
                    }
                    None => {
                        obj.add(*b"access_type", string("remove_duplicates_on_index"));
                        obj.add(*b"index_name", string(&name));
                        format!("Remove duplicates from input sorted on {name}")
                    }
                }
            }
            AccessPathKind::Weedout { child, tables } => {
                let names: Vec<_> = tables.iter().map(|&t| self.alias(t)).collect();
                obj.add(*b"tables", JsonDom::Array(names.iter().map(|n| string(n)).collect()));
                obj.add(*b"semijoin_strategy", string("weedout"));
                children.push(Child::new(child));
                let names = match &names[..] {
                    [one] => one.clone(),
                    _ => format!("({})", names.join(", ")),
                };
                format!("Remove duplicate {names} rows using temporary table (weedout)")
            }
            AccessPathKind::TemptableAggregate(a) => {
                access(obj, "temp_table_aggregate");
                table_path = Some(&a.table_path);
                children.push(Child::new(&a.child));
                "Aggregate using temporary table".into()
            }
            AccessPathKind::LimitOffset {
                child,
                limit,
                offset,
                count_all_rows,
                ..
            } => {
                access(obj, "limit");
                let mut what = match (*limit, *offset) {
                    (limit, 0) => format!("Limit: {limit} row(s)"),
                    (HA_POS_ERROR, offset) => format!("Offset: {offset} row(s)"),
                    (limit, offset) => format!("Limit/Offset: {}/{offset} row(s)", limit - offset),
                };
                obj.add(*b"limit", JsonDom::Int(*limit as i64));
                obj.add(*b"limit_offset", JsonDom::Int(*offset as i64));
                if *count_all_rows {
                    obj.add(*b"count_all_rows", JsonDom::Boolean(true));
                    what += " (no early end due to SQL_CALC_FOUND_ROWS)";
                }
                children.push(Child::new(child));
                what
            }
            AccessPathKind::Stream(s) => {
                access(obj, "stream");
                let mut child = Child::new(&s.child);
                child.join = s.ref_slice.is_none().then_some(s.block);
                children.push(child);
                "Stream results".into()
            }
            AccessPathKind::Window(w) => {
                access(obj, "window");
                let window = &self.lex.windows[w.window as usize];
                let mut what = match w.needs_buffering {
                    false => "Window aggregate: ",
                    true if self.lex.recomputes_frames(self.items, w.window) => {
                        obj.add(*b"buffering", JsonDom::Boolean(true));
                        obj.add(*b"multi_pass", JsonDom::Boolean(true));
                        "Window multi-pass aggregate with buffering: "
                    }
                    true => {
                        obj.add(*b"buffering", JsonDom::Boolean(true));
                        "Window aggregate with buffering: "
                    }
                }
                .to_string();
                let functions: Vec<String> = window.functions.iter().map(|&f| self.item(f)).collect();
                what += &functions.join(", ");
                let functions = functions.iter().map(|f| string(f)).collect();
                obj.add(*b"functions", JsonDom::Array(functions));
                children.push(Child::new(&w.child));
                for &(item, _) in &w.items_to_copy {
                    self.add_subqueries(item, "projection", children);
                }
                what
            }
            AccessPathKind::Materialize(m) => {
                access(obj, "materialize");
                table_path = Some(&m.table_path);
                self.materialize(m, obj, children)
            }
            AccessPathKind::MaterializedTableFunction(_) => {
                access(obj, "materialized_table_function");
                "Materialize table function".into()
            }
            AccessPathKind::Append { children: parts } => {
                access(obj, "append");
                for (part, block) in parts {
                    let mut child = Child::new(part);
                    child.join = Some(*block);
                    children.push(child);
                }
                "Append".into()
            }
            AccessPathKind::CacheInvalidator { child, name, .. } => {
                access(obj, "invalidate_materialized_tables");
                obj.add(*b"table_name", string(&text(name)));
                children.push(Child::new(child));
                format!("Invalidate materialized tables (row from {})", text(name))
            }
            AccessPathKind::UnqualifiedCount { table } => {
                access(obj, "count_rows");
                self.add_table_info(obj, *table);
                format!("Count rows in {}", self.alias(*table))
            }
        };
        obj.add(*b"operation", string(&description));
        table_path
    }

    /// `ExplainAccessPath`
    fn path(
        &mut self,
        path: &'a AccessPath,
        materialized: Option<&AccessPath>,
        join: Option<QueryBlockId>,
        mut is_root_of_join: bool,
        mut obj: JsonObject,
    ) -> JsonObject {
        let mut children = Vec::new();
        let table_path = self.members(path, join, &mut obj, &mut children);
        self.add_costs(path, materialized, &mut obj);
        let mut delayed_root_of_join = false;
        if matches!(path.kind, AccessPathKind::Stream(_) | AccessPathKind::Materialize(_)) {
            delayed_root_of_join = std::mem::replace(&mut is_root_of_join, false);
        }
        if is_root_of_join && !matches!(path.kind, AccessPathKind::ZeroRows { .. }) {
            let mut selected = self.paths_of_select_list(join);
            selected.retain(|s| !children.iter().any(|c| std::ptr::eq(c.path, s.path)));
            self.add_children(&mut obj, selected, join, true, "inputs_from_select_list");
        }
        self.add_children(&mut obj, children, join, delayed_root_of_join, "inputs");
        let Some(table_path) = table_path else {
            return obj;
        };
        // `AssignParentPath`: what fills a table stands below what reads it.
        let filled = matches!(path.kind, AccessPathKind::Materialize(_)).then_some(path);
        let mut reader = self.path(table_path, filled, join, false, JsonObject::default());
        let mut bottom = &mut reader;
        while bottom.get(b"inputs").is_some() {
            let Some(JsonDom::Array(inputs)) = bottom.get_mut(b"inputs") else {
                unreachable!("it is a list");
            };
            let Some(JsonDom::Object(first)) = inputs.first_mut() else {
                unreachable!("it has an object");
            };
            bottom = first;
        }
        bottom.add(*b"inputs", JsonDom::Array(vec![JsonDom::Object(obj)]));
        reader
    }

    /// `AddChildrenToObject`
    fn add_children(
        &mut self,
        obj: &mut JsonObject,
        children: Vec<Child<'a>>,
        parent_join: Option<QueryBlockId>,
        parent_is_root: bool,
        name: &str,
    ) {
        if children.is_empty() {
            return;
        }
        let mut list = Vec::with_capacity(children.len());
        for child in children {
            let join = child.join.or(parent_join);
            let is_root = join != parent_join || parent_is_root;
            let mut made = self.path(child.path, None, join, is_root, child.obj);
            if !child.description.is_empty() {
                made.add(*b"heading", string(&child.description));
            }
            list.push(JsonDom::Object(made));
        }
        obj.add(name.as_bytes(), JsonDom::Array(list));
    }

    /// `ExplainQueryPlan` of the statement's query: the object `query_plan`. `insert`: the table that INSERT or REPLACE writes, and the word.
    pub fn query_plan(&mut self, change: Option<&RowsChange>) -> JsonObject {
        let unit = self.lex.unit.expect("the statement has a query");
        let is_simple = self.lex.is_simple(unit);
        let join = is_simple.then(|| self.lex[unit].query_blocks[0]);
        let obj = match &self.lex[unit].root_access_path {
            Some(path) => self.path(path, None, join, is_simple, JsonObject::default()),
            None => {
                let mut obj = JsonObject::default();
                obj.add(*b"operation", string("Rows fetched before execution"));
                obj.add(*b"access_type", string("rows_fetched_before_execution"));
                obj
            }
        };
        let Some(change) = change else {
            return obj;
        };
        let mut dml = JsonObject::default();
        match change {
            RowsChange::Insert(table, word) => {
                dml.add(*b"operation", string(&format!("{word} into {}", self.alias(*table))));
                dml.add(*b"inputs", JsonDom::Array(vec![JsonDom::Object(obj)]));
                self.add_table_info(&mut dml, *table);
                if self.lex[unit].root_access_path.is_none() {
                    let access = format!("{}_values", word.to_lowercase());
                    dml.add(*b"access_type", string(&access));
                }
            }
            RowsChange::Update(tables) | RowsChange::Delete(tables) => {
                let is_update = matches!(change, RowsChange::Update(_));
                let names = tables.iter().map(|&(table, immediate)| {
                    let how = if immediate { "immediate" } else { "buffered" };
                    format!("{} ({how})", self.alias(table))
                });
                let names = names.collect::<Vec<_>>().join(", ");
                let word = if is_update { "Update" } else { "Delete from" };
                dml.add(*b"operation", string(&format!("{word} {names}")));
                if let Some(path) = self.lex[unit].root_access_path.as_ref().filter(|_| !is_update) {
                    // `EstimateDeleteRowsCost`
                    let buffered = tables.iter().filter(|t| !t.1).count() as f64;
                    let mut path = path.clone();
                    path.cost += MATERIALIZE_ONE_ROW_COST * buffered * path.num_output_rows;
                    self.add_costs(&path, None, &mut dml);
                    dml.add(*b"tables", string(&names));
                    dml.add(*b"access_type", string("delete_rows"));
                }
                dml.add(*b"inputs", JsonDom::Array(vec![JsonDom::Object(obj)]));
            }
        }
        dml
    }

    /// What is said of a statement that no iterators run.
    pub fn not_executable() -> JsonObject {
        let mut obj = JsonObject::default();
        obj.add(*b"operation", string("<not executable by iterator executor>"));
        obj
    }

    /// `Explain_format_JSON::ExplainJsonToString` of the whole.
    pub fn json(plan: JsonObject, query: Vec<u8>, query_type: &str) -> Vec<u8> {
        let mut obj = JsonObject::default();
        obj.add(*b"query_plan", JsonDom::Object(plan));
        if !query.is_empty() {
            obj.add(*b"query", JsonDom::String(query.into()));
        }
        obj.add(*b"query_type", string(query_type));
        obj.add(*b"json_schema_version", string("2.0"));
        let mut out = Vec::new();
        let dom = JsonDom::Object(obj);
        let _ = JsonRef::Dom(&dom).to_pretty_string(&mut out, usize::MAX);
        out
    }

    /// `ExplainPrintTreeNode`
    pub fn tree(obj: &JsonObject, level: usize, out: &mut String) {
        let indent = |level: usize| " ".repeat(level * 4);
        let member = |name: &str| match obj.get(name.as_bytes()) {
            Some(JsonDom::String(value)) => text(value),
            _ => String::new(),
        };
        *out += &format!("{}-> {}", indent(level), member("operation"));
        ExplainPaths::tree_costs(obj, out);
        for (name, level) in [("inputs", level + 1), ("inputs_from_select_list", level)] {
            let Some(JsonDom::Array(children)) = obj.get(name.as_bytes()) else {
                continue;
            };
            for child in children {
                let JsonDom::Object(child) = child else {
                    continue;
                };
                match child.get(b"heading") {
                    Some(JsonDom::String(heading)) => {
                        *out += &format!("{}-> {}\n", indent(level), text(heading));
                        ExplainPaths::tree(child, level + 1, out);
                    }
                    _ => ExplainPaths::tree(child, level, out),
                }
            }
        }
    }

    /// `ExplainPrintCosts`
    fn tree_costs(obj: &JsonObject, out: &mut String) {
        let number = |name: &str| match obj.get(name.as_bytes()) {
            Some(JsonDom::Double(value)) => Some(*value),
            Some(JsonDom::Int(value)) => Some(*value as f64),
            _ => None,
        };
        let show = |name: &str| number(name).map(format_number_readably).unwrap_or_default();
        let has_cost = number("estimated_total_cost").is_some();
        if has_cost {
            let first = match number("estimated_first_row_cost") {
                Some(cost) => format!("{}..", format_number_readably(cost)),
                None => String::new(),
            };
            *out += &format!(
                "  (cost={first}{} rows={})",
                show("estimated_total_cost"),
                show("estimated_rows")
            );
        }
        if let Some(rows) = obj.get(b"actual_rows") {
            *out += if has_cost { " " } else { "  " };
            *out += &match rows {
                JsonDom::Null => "(never executed)".to_string(),
                _ => format!(
                    "(actual time={}..{} rows={} loops={})",
                    show("actual_first_row_ms"),
                    show("actual_last_row_ms"),
                    show("actual_rows"),
                    show("actual_loops"),
                ),
            };
        }
        out.push('\n');
    }
}
