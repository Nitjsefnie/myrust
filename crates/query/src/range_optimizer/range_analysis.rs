// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/range_optimizer/range_analysis.cc.

//! From a condition to the intervals of keys that it allows.
//! Not here: members of JSON arrays.

use super::tree::*;
use crate::Resolver;
use crate::sql_optimizer::Optimizer;
use errors::{ER_CAPACITY_EXCEEDED, ER_CAPACITY_EXCEEDED_IN_RANGE_OPTIMIZER};
use gis::rtree_support::{MBR_LEN, get_mbr_from_store, write_mbr};
use handler::{
    FieldKind, FieldType, GeometryType, HA_PART_KEY_SEG, HA_REVERSE_SORT, ItemResult, KeyPart, RkeyFunction,
    TypeConversionStatus,
};
use item::item_cmpfunc::{ItemFuncBetween, ItemFuncIn, ItemFuncLike, TrigType};
use item::*;
use parser::OptHints;
use session::{Reported, Severity};
use std::cell::Cell;
use std::rc::Rc;

/// `RANGE_OPT_PARAM`: the keys that are looked at, each with its parts.
pub struct RangeOptParam {
    pub table: TableId,
    pub tab: usize,
    /// `real_keynr`
    pub keys: Vec<u32>,
    /// Which of them are R-trees: a bit for each
    pub spatial: u64,
    pub fields: Vec<Rc<handler::Field>>,
    pub key_parts: Vec<Vec<KeyPart>>,
    pub prev_tables: TableMap,
    pub read_tables: TableMap,
    pub current_table: TableMap,
    pub remove_jump_scans: bool,
    /// Of the key that was looked at last: statistics say how many rows a value has.
    pub use_index_statistics: Cell<bool>,
    pub memory: RangeMemory,
}

type Tree = Option<SelTree>;

/// `rev_functype`
fn reversed(op: Functype) -> Option<Functype> {
    Some(match op {
        Functype::Eq => Functype::Eq,
        Functype::Equal => Functype::Equal,
        Functype::Ne => Functype::Ne,
        Functype::Lt => Functype::Gt,
        Functype::Gt => Functype::Lt,
        Functype::Le => Functype::Ge,
        Functype::Ge => Functype::Le,
        Functype::SpContains => Functype::SpWithin,
        Functype::SpWithin => Functype::SpContains,
        Functype::SpCovers => Functype::SpCoveredby,
        Functype::SpCoveredby => Functype::SpCovers,
        Functype::SpEquals
        | Functype::SpDisjoint
        | Functype::SpIntersects
        | Functype::SpTouches
        | Functype::SpCrosses
        | Functype::SpOverlaps => op,
        _ => return None,
    })
}

/// `is_spatial_operator`
fn is_spatial_operator(op: Option<Functype>) -> bool {
    op.is_some_and(|op| Functype::SpEquals as u32 <= op as u32 && op as u32 <= Functype::SpInteriorringn as u32)
}

/// How an R-tree is searched for a relation between its column and a value. The engines say WITHIN for what contains the value.
/// `None`: for no search.
fn mbr_function(op: Functype) -> Option<RkeyFunction> {
    Some(match op {
        Functype::SpEquals => RkeyFunction::MbrEqual,
        Functype::SpDisjoint => RkeyFunction::MbrDisjoint,
        Functype::SpIntersects | Functype::SpTouches | Functype::SpCrosses | Functype::SpOverlaps => {
            RkeyFunction::MbrIntersect
        }
        Functype::SpWithin => RkeyFunction::MbrContain,
        Functype::SpContains => RkeyFunction::MbrWithin,
        _ => return None,
    })
}

impl RangeOptParam {
    fn is_spatial(&self, key: usize) -> bool {
        self.spatial >> key & 1 != 0
    }
}

impl Optimizer<'_, '_> {
    /// `get_mm_tree` of a whole condition. With more intervals than the memory takes the condition says nothing, and a warning tells it.
    pub fn range_tree(&mut self, param: &RangeOptParam, cond: ItemId) -> Result<Tree, Reported> {
        let tree = self.get_mm_tree(param, cond)?;
        if !param.memory.is_exceeded() {
            return Ok(tree);
        }
        let thd = &mut *self.r.thd;
        let most = thd.variables.range_optimizer_max_mem_size;
        let what = errors::text_in(ER_CAPACITY_EXCEEDED_IN_RANGE_OPTIMIZER, thd.message_language).to_owned();
        let args = [most.into(), "range_optimizer_max_mem_size".into(), (&what).into()];
        thd.push_warning(Severity::Warning, ER_CAPACITY_EXCEEDED, &args);
        Ok(None)
    }

    fn and_trees(&self, param: &RangeOptParam, a: Tree, b: Tree) -> Tree {
        tree_and(a, b, &param.memory)
    }

    fn or_trees(&self, param: &RangeOptParam, a: Tree, b: Tree) -> Tree {
        tree_or(param.remove_jump_scans, a, b, &param.memory)
    }

    /// A column that is no reference to a query further out.
    fn own_field(&self, id: ItemId) -> Option<ItemId> {
        if self.r.items[id].base.used_tables & OUTER_REF_TABLE_BIT != 0 {
            return None;
        }
        let real = self.r.items.real_item(id);
        matches!(self.kind(real), ItemKind::Field(_)).then_some(real)
    }

    /// `get_mm_tree`
    fn get_mm_tree(&mut self, param: &RangeOptParam, cond: ItemId) -> Result<Tree, Reported> {
        if param.memory.is_exceeded() {
            return Ok(None);
        }
        let mut cond = cond;
        match self.trigger(cond) {
            Some((_, TrigType::IsNotNullCompl)) => cond = self.args(cond)[0],
            Some(_) => return Ok(None),
            None => {}
        }
        if let ItemKind::Cond(c) = self.kind(cond) {
            let (is_and, list) = (c.is_and, c.list.clone());
            let mut tree = None;
            for (i, item) in list.into_iter().enumerate() {
                let new = self.get_mm_tree(param, item)?;
                tree = match (i, is_and) {
                    (0, _) => new,
                    (_, true) => self.and_trees(param, tree, new),
                    _ => self.or_trees(param, tree, new),
                };
                let kind = tree.as_ref().map(|t| t.kind);
                let is_settled = match is_and {
                    true => kind == Some(TreeType::Impossible),
                    false => i > 0 && kind.is_none_or(|k| k == TreeType::Always),
                };
                if is_settled {
                    break;
                }
            }
            return Ok(tree);
        }
        if self.r.items[cond].base.const_item() && !self.is_expensive(cond) {
            let holds = self.r.eval_item(cond, |cx| cx.val_int(cond))??.unwrap_or(0) != 0;
            let kind = if holds { TreeType::Always } else { TreeType::Impossible };
            return Ok(Some(SelTree::of_type(kind, param.keys.len())));
        }
        let Some(functype) = self.functype(cond) else {
            return Ok(None);
        };
        let args = self.args(cond);
        match functype {
            Functype::Between => {
                let negated = self.imp::<ItemFuncBetween>(cond).is_some_and(|b| b.negated);
                self.between_tree(param, cond, &args, negated)
            }
            Functype::In => {
                let real = self.r.items.real_item(args[0]);
                let negated = self.imp::<ItemFuncIn>(cond).is_some_and(|i| i.negated);
                match self.kind(real) {
                    ItemKind::Field(_) if self.own_field(args[0]).is_some() => {
                        self.for_equal_fields(param, cond, real, &args[1..], &mut |o, field| {
                            o.in_tree(param, cond, field, &args[1..], negated)
                        })
                    }
                    ItemKind::Row(list) if !negated => {
                        let list = list.clone();
                        self.row_in_tree(param, cond, &list, &args[1..])
                    }
                    _ => Ok(None),
                }
            }
            Functype::MultiEq => {
                let (fields, constant) = self.multi_eq(cond);
                let fields: Vec<_> = fields.into();
                let Some(value) = constant else {
                    return Ok(None);
                };
                let mut tree = None;
                for field in fields {
                    let of_field = self.r.items[field].base.used_tables;
                    let known = param.prev_tables | param.read_tables | param.current_table;
                    if (self.r.items[value].base.used_tables | of_field) & !known == 0 {
                        let new = self.get_mm_parts(param, cond, field, Functype::Eq, Some(value))?;
                        tree = self.and_trees(param, tree, new);
                    }
                }
                Ok(tree)
            }
            Functype::Isnull | Functype::Isnotnull => match self.own_field(args[0]) {
                Some(field) => self.for_equal_fields(param, cond, field, &[], &mut |o, field| {
                    o.get_mm_parts(param, cond, field, functype, None)
                }),
                None => Ok(None),
            },
            Functype::Like => match self.own_field(args[0]) {
                Some(field) => self.for_equal_fields(param, cond, field, &args[1..2], &mut |o, field| {
                    o.get_mm_parts(param, cond, field, Functype::Like, Some(args[1]))
                }),
                None => Ok(None),
            },
            _ => {
                let Some(rev) = reversed(functype) else {
                    return Ok(None);
                };
                let mut tree = None;
                for (this, other, op) in [(0, 1, functype), (1, 0, rev)] {
                    if let Some(field) = self.own_field(args[this]).filter(|_| tree.is_none()) {
                        let value = args[other];
                        tree = self.for_equal_fields(param, cond, field, &[value], &mut |o, field| match op {
                            Functype::Ne => o.get_ne_mm_tree(param, cond, field, value, value),
                            _ => o.get_mm_parts(param, cond, field, op, Some(value)),
                        })?;
                    }
                }
                Ok(tree)
            }
        }
    }

    pub(crate) fn imp<T: 'static>(&self, id: ItemId) -> Option<&T> {
        match self.kind(id) {
            ItemKind::Func(f) => f.imp.as_any().downcast_ref(),
            _ => None,
        }
    }

    /// `get_full_func_mm_tree`: for the column and all it is equal to.
    fn for_equal_fields(
        &mut self,
        param: &RangeOptParam,
        _cond: ItemId,
        field: ItemId,
        others: &[ItemId],
        make: &mut dyn FnMut(&mut Self, ItemId) -> Result<Tree, Reported>,
    ) -> Result<Tree, Reported> {
        let known = param.prev_tables | param.read_tables | param.current_table;
        let used = others.iter().fold(0, |all, &v| match self.r.items.real_item(v) {
            real if real == field => all,
            real => all | self.r.items[real].base.used_tables,
        });
        let fits = |o: &Self, f: ItemId| (used | o.r.items[f].base.used_tables) & !known == 0;
        let mut tree = None;
        if fits(self, field) {
            tree = make(self, field)?;
        }
        let equal = match self.kind(field) {
            ItemKind::Field(f) => f.item_equal,
            _ => None,
        };
        if let Some(equal) = equal {
            for other in self.multi_eq(equal).0.to_vec() {
                if self.field_pos(other) != self.field_pos(field) && fits(self, other) {
                    let new = make(self, other)?;
                    tree = self.and_trees(param, tree, new);
                }
            }
        }
        Ok(tree)
    }

    fn between_tree(
        &mut self,
        param: &RangeOptParam,
        cond: ItemId,
        args: &[ItemId],
        negated: bool,
    ) -> Result<Tree, Reported> {
        let mut tree = None;
        if let Some(field) = self.own_field(args[0]) {
            tree = self.for_equal_fields(param, cond, field, &args[1..], &mut |o, field| {
                if negated {
                    return o.get_ne_mm_tree(param, cond, field, args[1], args[2]);
                }
                let from = o.get_mm_parts(param, cond, field, Functype::Ge, Some(args[1]))?;
                let Some(from) = from else {
                    return Ok(None);
                };
                let to = o.get_mm_parts(param, cond, field, Functype::Le, Some(args[2]))?;
                Ok(o.and_trees(param, Some(from), to))
            })?;
        }
        // `is_between_bound_evaluable_now`: after the tables are locked a value of this execution is known, too.
        let evaluable = |&a: &ItemId| self.r.items[a].base.const_for_execution();
        let all_evaluable = args[1..].iter().all(evaluable);
        let mut bound_tree = None;
        for (i, &arg) in args.iter().enumerate().skip(1) {
            let Some(field) = self.own_field(arg) else {
                if negated {
                    bound_tree = None;
                    break;
                }
                continue;
            };
            let op = match (negated, i) {
                (true, 1) => Functype::Gt,
                (true, _) => Functype::Lt,
                (false, 1) => Functype::Le,
                (false, _) => Functype::Ge,
            };
            let new = self.for_equal_fields(param, cond, field, &[args[0]], &mut |o, field| {
                o.get_mm_parts(param, cond, field, op, Some(args[0]))
            })?;
            // With NOT the parts are joined by OR.
            // Reversed, for the column is the bound: `x NOT BETWEEN c AND …` is `c > x`.
            bound_tree = match (negated, bound_tree) {
                (true, None) => new,
                (true, known) => self.or_trees(param, known, new),
                (false, known) => self.and_trees(param, known, new),
            };
            if negated && bound_tree.is_none() {
                break;
            }
        }
        if !all_evaluable || bound_tree.is_some() {
            tree = self.and_trees(param, tree, bound_tree);
        }
        Ok(tree)
    }

    fn get_ne_mm_tree(
        &mut self,
        param: &RangeOptParam,
        cond: ItemId,
        field: ItemId,
        lt_value: ItemId,
        gt_value: ItemId,
    ) -> Result<Tree, Reported> {
        let less = self.get_mm_parts(param, cond, field, Functype::Lt, Some(lt_value))?;
        if less.is_none() {
            return Ok(None);
        }
        let greater = self.get_mm_parts(param, cond, field, Functype::Gt, Some(gt_value))?;
        Ok(self.or_trees(param, less, greater))
    }

    /// `get_func_mm_tree_from_in_predicate`
    fn in_tree(
        &mut self,
        param: &RangeOptParam,
        cond: ItemId,
        field: ItemId,
        values: &[ItemId],
        negated: bool,
    ) -> Result<Tree, Reported> {
        const NOT_IN_IGNORE_THRESHOLD: usize = 1000;
        if negated && values.len() > NOT_IN_IGNORE_THRESHOLD {
            return Ok(None);
        }
        let mut tree = None;
        for (i, &value) in values.iter().enumerate() {
            if negated && matches!(self.kind(value), ItemKind::Null) {
                continue;
            }
            let new = match negated {
                true => self.get_ne_mm_tree(param, cond, field, value, value)?,
                false => self.get_mm_parts(param, cond, field, Functype::Eq, Some(value))?,
            };
            tree = match (i, negated) {
                (0, _) => new,
                (_, true) => self.and_trees(param, tree, new),
                _ => self.or_trees(param, tree, new),
            };
            if tree.is_none() {
                break;
            }
        }
        Ok(tree)
    }

    fn row_in_tree(
        &mut self,
        param: &RangeOptParam,
        cond: ItemId,
        columns: &[ItemId],
        rows: &[ItemId],
    ) -> Result<Tree, Reported> {
        let mut all = Some(SelTree::of_type(TreeType::Impossible, param.keys.len()));
        for &row in rows {
            let ItemKind::Row(values) = self.kind(row) else {
                return Ok(None);
            };
            let values = values.clone();
            let mut of_row = None;
            for (&column, &value) in columns.iter().zip(&values) {
                if !matches!(self.kind(column), ItemKind::Field(_)) {
                    return Ok(None);
                }
                let new = self.get_mm_parts(param, cond, column, Functype::Eq, Some(value))?;
                of_row = self.and_trees(param, of_row, new);
                if of_row.is_none() {
                    return Ok(None);
                }
            }
            all = self.or_trees(param, all, of_row);
        }
        Ok(all)
    }

    /// `get_mm_parts`: the interval for every part of a key that is this column.
    fn get_mm_parts(
        &mut self,
        param: &RangeOptParam,
        cond: ItemId,
        column: ItemId,
        op: Functype,
        value: Option<ItemId>,
    ) -> Result<Tree, Reported> {
        let (table, index) = self.field_pos(column);
        if table != param.table {
            return Ok(None);
        }
        let used = value.map_or(0, |v| self.r.items[v].base.used_tables);
        if used & !(param.prev_tables | param.read_tables) != 0 {
            return Ok(None);
        }
        let mut tree: Tree = None;
        for (key, parts) in param.key_parts.iter().enumerate() {
            for (part, info) in parts.iter().enumerate() {
                let is_spatial = param.is_spatial(key);
                if info.field_index != index || is_spatial_operator(self.functype(cond)) && !is_spatial {
                    continue;
                }
                let tree = tree.get_or_insert_with(|| SelTree::new(param.keys.len()));
                let field = &param.fields[index as usize];
                let root = if used & !param.read_tables == 0 {
                    let leaf = self.get_mm_leaf(param, cond, column, key, part, op, value, &mut tree.inexact)?;
                    let Some(leaf) = leaf else {
                        continue;
                    };
                    if leaf.kind == RootType::Impossible {
                        tree.kind = TreeType::Impossible;
                        return Ok(Some(std::mem::take(tree)));
                    }
                    leaf
                } else {
                    if value.is_some_and(|v| !self.may_compare_in_index(cond, column, op, v)) {
                        self.warn_range_not_applicable(param, key, column);
                        return Ok(None);
                    }
                    SelRoot::of_type(RootType::MaybeKey, field, part as u16)
                };
                param.memory.take_root(root.args.len());
                let known = tree.keys[key].take();
                tree.keys[key] = sel_add(known, Some(Rc::new(root)), &param.memory);
            }
        }
        Ok(tree.filter(SelTree::has_keys))
    }

    /// `comparable_in_index` of the range optimizer: the collation of the comparison has to be that of the key, too.
    pub(crate) fn may_compare_in_index(&self, cond: ItemId, column: ItemId, op: Functype, value: ItemId) -> bool {
        let field = self.r.items.field_of(column).expect("it is a column");
        let is_text =
            field.result_type() == ItemResult::String && self.r.items[value].result_type() == ItemResult::String;
        let collation = match self.functype(cond) {
            Some(Functype::Like) => self.imp(cond).and_then(ItemFuncLike::compare_collation),
            Some(Functype::In) => self.imp(cond).and_then(ItemFuncIn::compare_collation),
            _ => self.compare_collation(cond),
        };
        let of_field = field.sort_charset();
        if is_text
            && field.match_collation_to_optimize_range()
            && collation.is_some_and(|c| {
                !std::ptr::eq(c, of_field) && !(matches!(op, Functype::Eq | Functype::Equal) && c.is_binsort())
            })
        {
            return false;
        }
        self.comparable_in_index(column, value)
    }

    /// `warn_index_not_applicable` of the range optimizer
    fn warn_range_not_applicable(&mut self, param: &RangeOptParam, key: usize, column: ItemId) {
        // The columns of a partitioned table that stand in for a key are none.
        if param.tab != usize::MAX {
            let (table, field) = self.field_pos(column);
            self.warn_index_not_applicable("range", table, field, 1 << param.keys[key]);
        }
    }

    /// `get_mm_leaf`: the interval of one comparison. `None`: it says nothing.
    #[allow(clippy::too_many_arguments)]
    fn get_mm_leaf(
        &mut self,
        param: &RangeOptParam,
        cond: ItemId,
        column: ItemId,
        key: usize,
        part: usize,
        op: Functype,
        value: Option<ItemId>,
        inexact: &mut bool,
    ) -> Result<Option<SelRoot>, Reported> {
        let info = &param.key_parts[key][part];
        let field = &param.fields[info.field_index as usize];
        let ascending = info.key_part_flag & HA_REVERSE_SORT == 0;
        let impossible = || Ok(Some(SelRoot::of_type(RootType::Impossible, field, part as u16)));
        let root = |arg| Ok(Some(SelRoot::new(field, part as u16, ascending, arg)));
        let null_bytes = usize::from(field.is_nullable());
        let store_length = info.store_length as usize;
        let null_value = || {
            let mut value = vec![0; store_length];
            value[0] = 1;
            value
        };
        let Some(value) = value else {
            if self.r.lex.is_inner_table_of_outer_join(param.table) {
                return Ok(None);
            }
            if !field.is_nullable() {
                return if op == Functype::Isnull { impossible() } else { Ok(None) };
            }
            let mut arg = SelArg::value(null_value());
            if op == Functype::Isnotnull {
                (arg.min_flag, arg.max_flag) = (NEAR_MIN, NO_MAX_RANGE);
            }
            return root(arg);
        };
        if !self.may_compare_in_index(cond, column, op, value) {
            self.warn_range_not_applicable(param, key, column);
            return Ok(None);
        }
        let spatial = param.is_spatial(key);
        let rkey_func_flag = spatial.then(|| mbr_function(op)).flatten();
        if spatial && rkey_func_flag.is_none() {
            return Ok(None);
        }
        let table = &self.r.tables[param.table];
        let ranges = field.optimize_range(&*table.file, &table.share, param.keys[key], part as u32);
        if op == Functype::Like {
            if !ranges || field.cmp_type() != ItemResult::String {
                return Ok(None);
            }
            let escape = self.imp::<ItemFuncLike>(cond).and_then(ItemFuncLike::escape);
            let mut text = SqlString::default();
            // `Item_func_like::select_optimize`
            if self.r.eval_item(value, |cx| cx.val_str(value, &mut text))??.is_none()
                || matches!(text.as_bytes().first(), Some(b'%' | b'_'))
            {
                return Ok(None);
            }
            let Some(escape) = escape else {
                return Ok(None);
            };
            let is_varlen = store_length != info.length as usize + null_bytes;
            let offset = null_bytes + if is_varlen { 2 } else { 0 };
            let length = if is_varlen {
                store_length - offset
            } else {
                info.length as usize
            };
            let (mut min, mut max) = (vec![0; offset + length], vec![0; offset + length]);
            let found = field.charset.like_range(
                text.as_bytes(),
                escape as u8,
                b'_',
                b'%',
                &mut min[offset..],
                &mut max[offset..],
            );
            let Some((min_length, max_length)) = found else {
                return Ok(None);
            };
            *inexact = true;
            if is_varlen {
                min[null_bytes..offset].copy_from_slice(&(min_length as u16).to_le_bytes());
                max[null_bytes..offset].copy_from_slice(&(max_length as u16).to_le_bytes());
            }
            return root(SelArg {
                min_value: min.into(),
                max_value: max.into(),
                ..Default::default()
            });
        }
        if !ranges && !matches!(op, Functype::Eq | Functype::Equal) {
            return Ok(None);
        }
        // `save_value_and_handle_conversion`
        if !self.r.items[value].base.const_for_execution() || !self.r.evaluate_during_optimization(value, self.block) {
            return Ok(None);
        }
        // `ST_Contains(<polygon column>, <point>)`: the value may be of another type than the column.
        let any_geometry;
        let field = match (&field.kind, rkey_func_flag) {
            (FieldKind::Geometry { srid, .. }, Some(_)) => {
                *inexact = true;
                any_geometry = Rc::new(handler::Field {
                    kind: FieldKind::Geometry {
                        geometry_type: GeometryType::Geometry,
                        srid: *srid,
                    },
                    ..(**field).clone()
                });
                &any_geometry
            }
            _ => field,
        };
        let mut row = self.r.tables[param.table].share.new_record();
        let saved = self.r.thd.variables.sql_mode;
        self.r.thd.variables.sql_mode |= session::MODE_INVALID_DATES;
        let status = self.r.eval_item(value, |cx| {
            cx.save_in_field_no_warnings(value, field, Place::Row(&mut row), true)
        })?;
        self.r.thd.variables.sql_mode = saved;
        self.r.thd.check_error()?;
        let is_eq = matches!(op, Functype::Eq | Functype::Equal);
        let (is_less, is_greater) = (
            matches!(op, Functype::Lt | Functype::Le),
            matches!(op, Functype::Gt | Functype::Ge),
        );
        match status {
            TypeConversionStatus::Ok => {}
            TypeConversionStatus::NoteTruncated | TypeConversionStatus::WarnTruncated => *inexact = true,
            TypeConversionStatus::WarnInvalidString | TypeConversionStatus::WarnOutOfRange if is_eq => {
                return impossible();
            }
            TypeConversionStatus::ErrNullConstraintViolation => return impossible(),
            TypeConversionStatus::WarnOutOfRange => {
                let is_number = field.field_type() != FieldType::Bit
                    && matches!(
                        field.result_type(),
                        ItemResult::Real | ItemResult::Int | ItemResult::Decimal
                    );
                if is_number {
                    let stored = field.val_int(self.r.thd, &row)?;
                    let too_large = stored > 0 || field.is_unsigned() && stored < 0;
                    if too_large && is_greater || !too_large && is_less {
                        return impossible();
                    }
                }
                return Ok(None);
            }
            TypeConversionStatus::NoteTimeTruncated => {
                if !(field.field_type() == FieldType::Date && (is_less || is_greater)) {
                    return if is_eq { impossible() } else { Ok(None) };
                }
            }
            _ => {
                *inexact = true;
                return Ok(None);
            }
        }
        let is_null = field.is_nullable() && field.is_null(&row);
        if op != Functype::Equal && is_null {
            return impossible();
        }
        let mut image = vec![0; store_length];
        if is_null {
            image[0] = 1;
        } else if spatial {
            // `itMBR`
            if let Some((_, mbr)) = get_mbr_from_store(None, field.string_data(&row)) {
                image[null_bytes..null_bytes + MBR_LEN].copy_from_slice(&write_mbr(&mbr));
            }
        } else {
            field.get_key_image(&row, &mut image[null_bytes..], info.length.into());
        }
        let mut arg = SelArg::value(image);
        if let Some(f) = rkey_func_flag {
            arg.set_gis_index_read_function(f);
            return root(arg);
        }
        let v = &self.r.items[value];
        let signed_value = !v.base.unsigned_flag && v.result_type() == ItemResult::Int;
        let unsigned_field = field.field_type() == FieldType::Bit || field.is_unsigned();
        if field.result_type() == ItemResult::Int
            && signed_value
            && unsigned_field
            && self.r.eval_item(value, |cx| cx.val_int(value))??.is_some_and(|v| v < 0)
        {
            if is_less {
                return impossible();
            }
            if is_greater {
                return Ok(None);
            }
        }
        if is_less || is_greater {
            let mut order = std::cmp::Ordering::Equal;
            let whole = info.key_part_flag & HA_PART_KEY_SEG == 0;
            if whole {
                order = self
                    .r
                    .eval_item(value, |cx| cx.stored_field_cmp_to_item(field, &row, value))??;
            }
            if is_less {
                if whole && (op == Functype::Lt && order.is_ge() || op == Functype::Le && order.is_gt()) {
                    arg.max_flag = NEAR_MAX;
                }
                if field.is_nullable() {
                    (arg.min_value, arg.min_flag) = (null_value().into(), NEAR_MIN);
                } else {
                    arg.min_flag = NO_MIN_RANGE;
                }
            } else {
                if whole && (op == Functype::Gt && order.is_le() || op == Functype::Ge && order.is_lt()) {
                    arg.min_flag = NEAR_MIN;
                }
                arg.max_flag = NO_MAX_RANGE;
            }
        }
        root(arg)
    }
}

impl Resolver<'_> {
    /// `setup_range_optimizer_param`: `None` if no key can be used.
    pub fn range_optimizer_param(&self, table: TableId, tab: usize, keys_to_use: u64) -> Option<RangeOptParam> {
        let share = &self.tables[table].share;
        let usable = |i: &u32| {
            let key = &share.keys[*i as usize];
            keys_to_use >> i & 1 != 0
                && !self.hint_key_state(table, *i, OptHints::NoRange, 0)
                && key.flags & handler::HA_FULLTEXT == 0
        };
        let keys: Vec<u32> = (0..share.keys.len() as u32).filter(usable).collect();
        if keys.is_empty() {
            return None;
        }
        Some(RangeOptParam {
            table,
            tab,
            spatial: (keys.iter().enumerate())
                .filter(|(_, k)| share.keys[**k as usize].flags & handler::HA_SPATIAL != 0)
                .fold(0, |all, (i, _)| all | 1 << i),
            key_parts: keys.iter().map(|&k| share.keys[k as usize].key_part.clone()).collect(),
            keys,
            fields: share.fields.iter().cloned().map(Rc::new).collect(),
            prev_tables: 0,
            read_tables: 0,
            current_table: self.lex[table].map,
            remove_jump_scans: true,
            use_index_statistics: Cell::new(false),
            memory: RangeMemory::new(self.thd),
        })
    }
}
