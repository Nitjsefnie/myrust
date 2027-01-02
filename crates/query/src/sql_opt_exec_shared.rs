// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/sql_opt_exec_shared.h, sql/sql_select.h (JOIN_TAB, POSITION, store_key), sql/sql_executor.h (QEP_TAB).

//! A table in the plan of a query block, and how its rows are found by a key.

use crate::{AccessPath, Weedout};
use handler::{Field, KeyPart, KeyPartMap, Record, TypeConversionStatus};
use item::{EvalContext, INNER_TABLE_BIT, ItemId, ItemKind, Items, Place, Saving, TableId, TableMap};
use session::{CheckFields, MODE_NO_ZERO_DATE, MODE_NO_ZERO_IN_DATE};
use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;

/// `join_type`
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum JoinType {
    #[default]
    Unknown,
    System,
    Const,
    EqRef,
    Ref,
    All,
    Range,
    IndexScan,
    Ft,
    RefOrNull,
    IndexMerge,
}

/// `QEP_TAB::enum_op_type`
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum OpType {
    #[default]
    None,
    Materialize,
    AggregateThenMaterialize,
    AggregateIntoTmpTable,
    WindowingFunction,
    Aggregate,
    Bnl,
    Bka,
}

pub const KEY_OPTIMIZE_EXISTS: u8 = 1;
pub const KEY_OPTIMIZE_REF_OR_NULL: u8 = 2;

/// `FT_KEYPART`: the part of a FULLTEXT index that a MATCH has a value for, which are all
pub const FT_KEYPART: u32 = 26;

/// `Key_use`: a part of a key that a condition gives a value.
#[derive(Clone, Debug)]
pub struct KeyUse {
    pub table_ref: TableId,
    pub val: ItemId,
    pub used_tables: TableMap,
    pub key: u32,
    pub keypart: u32,
    pub optimize: u8,
    pub ref_table_rows: u64,
    pub null_rejecting: bool,
    /// `cond_guard`: the column of a left operand of IN that the condition does not count without.
    pub cond_guard: Option<(ItemId, usize)>,
    /// `sj_pred_no`: which of the columns of a semijoin it is about.
    pub sj_pred_no: Option<u32>,
    /// What `find_best_ref` notes in the first of its key.
    pub bound_keyparts: KeyPartMap,
    pub fanout: f64,
    pub read_cost: f64,
}

impl KeyUse {
    /// `keypart_map`
    pub fn keypart_map(&self) -> KeyPartMap {
        if self.keypart == FT_KEYPART {
            0
        } else {
            1 << self.keypart
        }
    }
}

/// `POSITION`: a table's place in a plan, with what reading it there costs.
#[derive(Clone, Debug, Default)]
pub struct Position {
    pub rows_fetched: f64,
    pub read_cost: f64,
    pub filter_effect: f32,
    pub prefix_rowcount: f64,
    pub prefix_cost: f64,
    /// `table`: the number of the `JoinTab`.
    pub tab: usize,
    /// The first `KeyUse` of the key.
    pub key: Option<usize>,
    pub ref_depend_map: TableMap,
    pub use_join_buffer: bool,
    /// How the rows of semijoins that are complete with this table are kept from giving duplicates, and how many tables that covers.
    pub sj_strategy: SjStrategy,
    pub n_sj_tables: usize,
    /// Semijoined tables so far that may still give duplicates.
    pub dups_producing_tables: TableMap,
    pub first_firstmatch_table: Option<usize>,
    pub first_firstmatch_rtbl: TableMap,
    pub firstmatch_need_tables: TableMap,
    pub first_loosescan_table: Option<usize>,
    pub loosescan_need_tables: TableMap,
    /// The index whose order tells duplicates, and how many of its parts do.
    pub loosescan_key: Option<u32>,
    pub loosescan_parts: u32,
    pub first_dupsweedout_table: usize,
    pub dupsweedout_tables: TableMap,
    pub sjm_scan_need_tables: TableMap,
    pub sjm_scan_last_inner: usize,
    pub cur_embedding_map: u64,
}

/// `SJ_OPT_…`
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SjStrategy {
    #[default]
    None,
    DupsWeedout,
    FirstMatch,
    LooseScan,
    MaterializeLookup,
    MaterializeScan,
}

impl SjStrategy {
    /// `sj_is_materialize_strategy`
    pub fn is_materialize(self) -> bool {
        matches!(self, SjStrategy::MaterializeLookup | SjStrategy::MaterializeScan)
    }
}

/// `Semijoin_mat_optimize`: what it costs to put the inner tables of a semijoin into a table of their own.
#[derive(Clone, Debug, Default)]
pub struct SemijoinMatOptimize {
    /// The best plan of the inner tables; empty: it cannot be done.
    pub positions: Vec<Position>,
    pub lookup_allowed: bool,
    pub scan_allowed: bool,
    pub expected_rowcount: f64,
    pub materialization_cost: f64,
    pub lookup_cost: f64,
    pub scan_cost: f64,
    /// `mat_fields`: items for the columns of the table.
    pub mat_fields: Vec<ItemId>,
}

/// `Semijoin_mat_exec`
#[derive(Clone, Debug)]
pub struct SemijoinMatExec {
    pub sj_nest: TableId,
    /// The inner tables stand at these places of the plan.
    pub inner_table_index: usize,
    pub table_count: usize,
}

/// `store_key`: writes the value of a part into the key.
#[derive(Clone, Debug)]
pub struct StoreKey {
    pub item: ItemId,
    to_field: Field,
    /// `store_key_const_item`: once is enough.
    is_const: bool,
    copied: bool,
    pub null_key: bool,
}

impl StoreKey {
    pub fn new(part: &KeyPart, fields: &[Field], offset: u32, item: ItemId, is_const: bool) -> StoreKey {
        let maybe_null = u32::from(part.null_bit != 0);
        let to_field =
            part.field(fields)
                .new_key_field(offset + maybe_null, offset, maybe_null as u8, part.length.into());
        StoreKey {
            item,
            to_field,
            is_const,
            copied: false,
            null_key: false,
        }
    }

    /// `store_key::copy`; `false`: no row can have the value.
    pub fn copy(&mut self, cx: &mut EvalContext, key: &mut Record) -> bool {
        if self.is_const && self.copied {
            return true;
        }
        let saved = (cx.thd.variables.sql_mode, cx.thd.check_for_truncated_fields);
        cx.thd.variables.sql_mode &= !(MODE_NO_ZERO_IN_DATE | MODE_NO_ZERO_DATE);
        cx.thd.check_for_truncated_fields = CheckFields::Ignore;
        let how = Saving {
            no_conversions: true,
            next_number: None,
        };
        if self.to_field.is_nullable() {
            self.to_field.set_notnull(key);
        }
        let status = cx.save_in_field(self.item, &self.to_field, Place::Row(key), how);
        (cx.thd.variables.sql_mode, cx.thd.check_for_truncated_fields) = saved;
        self.null_key = self.to_field.is_nullable() && self.to_field.is_null(key);
        use TypeConversionStatus::*;
        let stored = !cx.is_error() && matches!(status, Ok | NoteTruncated | WarnTruncated | NoteTimeTruncated);
        self.copied = stored;
        stored
    }
}

/// `Index_lookup`: the value that rows are looked up by in an index.
#[derive(Clone, Debug, Default)]
pub struct IndexLookup {
    pub key: Option<u32>,
    pub key_parts: u32,
    pub key_length: u32,
    pub key_buff: Record,
    /// `None`: the value is there already.
    pub key_copy: Vec<Option<StoreKey>>,
    pub items: Vec<ItemId>,
    pub null_rejecting: KeyPartMap,
    pub depend_map: TableMap,
    /// Where the NULL byte of a part stands that is looked up as NULL, too.
    pub null_ref_key: Option<u32>,
    pub disable_cache: bool,
    /// The last lookup found nothing that can be kept, or the record has another row since.
    pub key_err: Rc<Cell<bool>>,
    /// `keypart_hash`: the key is a hash number of all the items, as they are in the columns of this table.
    pub hash_table: Option<TableId>,
    /// `pushed_idx_cond`: what the engine tests on the entries of the index.
    pub index_condition: Option<ItemId>,
    /// `cond_guards`: the left operand of IN that a part gets its value from, if the part must not be used while that is NULL: its subquery, and
    /// the number of the column.
    pub cond_guards: Vec<Option<(ItemId, usize)>>,
}

impl IndexLookup {
    pub fn has_guarded_conds(&self) -> bool {
        self.cond_guards.iter().any(Option::is_some)
    }

    /// `key_copy[part]->name()`: where the value of a part comes from, as EXPLAIN shows it.
    pub fn reference(&self, items: &Items, item: ItemId, part: usize) -> String {
        let text = |name: &[u8]| String::from_utf8_lossy(name).into_owned();
        let copied = self.key_copy.get(part).is_none_or(Option::is_some);
        let real = items.real_item(item);
        match &items[real].kind {
            _ if !copied || items[item].base.const_for_execution() => "const".into(),
            ItemKind::Field(f) => {
                let part = |n: &Option<Arc<[u8]>>| n.as_deref().map(text).filter(|n| !n.is_empty());
                let names = [part(&f.ident.db_name), part(&f.ident.table_name)];
                let names = names.into_iter().flatten().chain([text(&f.ident.field_name)]);
                names.collect::<Vec<_>>().join(".")
            }
            _ => "func".into(),
        }
    }
}

/// `quick_type`
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum QuickType {
    #[default]
    None,
    Range,
    DynamicRange,
}

/// `JOIN_CACHE::enum_join_cache_type`
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum JoinCache {
    #[default]
    None,
    Bnl,
    Bka,
}

/// What the range optimizer has found out about the keys of a table: `TABLE::quick_keys`, `quick_rows` and the like.
#[derive(Clone, Debug, Default)]
pub struct QuickStats {
    pub keys: u64,
    pub possible_keys: u64,
    pub rows: Vec<u64>,
    pub key_parts: Vec<u32>,
    pub n_ranges: Vec<u32>,
    pub condition_rows: u64,
}

impl QuickStats {
    pub fn has(&self, key: u32) -> bool {
        self.keys >> key & 1 != 0
    }
}

/// `JOIN_TAB`, `QEP_TAB` and what they share. A place in the plan is `None` for `NO_PLAN_IDX`.
#[derive(Clone, Debug, Default)]
pub struct JoinTab {
    /// `None` for a temporary table that is not made yet.
    pub table: Option<TableId>,
    /// It is a table of FROM, not a temporary one.
    pub is_table_ref: bool,
    pub idx: usize,
    /// It has a place in the order that was chosen.
    pub position: Option<Position>,
    pub first_inner: Option<usize>,
    pub last_inner: Option<usize>,
    pub first_upper: Option<usize>,
    pub lookup: IndexLookup,
    pub index: u32,
    pub join_type: JoinType,
    /// The MATCH whose index is read, for `JoinType::Ft`.
    pub ft_func: Option<ItemId>,
    pub condition: Option<ItemId>,
    pub condition_is_pushed_to_sort: bool,
    pub keys: u64,
    pub records: u64,
    pub range_scan: Option<Box<AccessPath>>,
    pub quick: QuickStats,
    pub skip_scan_keys: u64,
    /// How many rows a range has is not asked for: its index is forced.
    pub skip_records_in_range: bool,
    /// `reginfo.impossible_range`
    pub impossible_range: bool,
    pub prefix_tables: TableMap,
    pub added_tables: TableMap,
    /// Its first `KeyUse`.
    pub keyuse: Option<usize>,
    /// The table or nest whose ON condition is its own (`m_join_cond_ref`).
    pub join_cond_ref: Option<TableId>,
    /// The multiple equalities of that condition.
    pub cond_equal: Option<usize>,
    pub worst_seeks: f64,
    pub const_keys: u64,
    pub checked_keys: u64,
    pub needed_reg: u64,
    pub found_records: u64,
    pub read_time: f64,
    pub dependent: TableMap,
    pub key_dependent: TableMap,
    pub used_fieldlength: u32,
    pub use_quick: QuickType,
    pub use_join_cache: JoinCache,
    /// The keys whose ranges `test_if_skip_sort_order` has looked at.
    pub quick_order_tested: u64,
    pub embedding_map: u64,
    pub reversed_access: bool,
    // `QEP_TAB`
    pub op_type: OpType,
    /// Which list of items is right for its rows.
    pub ref_item_slice: Option<usize>,
    pub having: Option<ItemId>,
    pub filesort: Option<Box<crate::Filesort>>,
    /// `TABLE::const_key_parts`: by key, the parts that WHERE gives one value.
    pub const_key_parts: Vec<u64>,
    /// `TABLE::cond_set`: the columns that WHERE names.
    pub cond_set: handler::Bitmap,
    pub tmp_table_param: Option<Box<crate::TempTableParam>>,
    pub needs_duplicate_removal: bool,
    /// The outer tables, a new row of which makes a lateral derived table out of date.
    pub invalidators: Vec<(String, crate::iterators::Generation)>,
    /// `stats.records` as the optimizer sees it: of a table that is not filled yet it is an estimate.
    pub stats_records: u64,
    pub not_used_in_distinct: bool,
    /// The semijoin or antijoin whose inner table it is.
    pub emb_sj_nest: Option<TableId>,
    pub sj_mat_exec: Option<SemijoinMatExec>,
    /// The semijoin into whose table its rows are put.
    pub materialized_in: Option<TableId>,
    /// `firstmatch_return`: with the first match here the table of this number is read on; `Some(None)`: there is none before.
    pub firstmatch_return: Option<Option<usize>>,
    /// `match_tab`, `loosescan_key_len`: the last table of the LooseScan that begins here, and the bytes of the key that tell duplicates.
    pub loose_scan: Option<(usize, u32)>,
    /// `flush_weedout_table`, `check_weed_out_table`: a weedout begins or ends here.
    pub flush_weedout: Option<Weedout>,
    pub check_weedout: Option<Weedout>,
}

impl JoinTab {
    pub fn is_inner_table_of_outer_join(&self) -> bool {
        self.first_inner.is_some()
    }
    pub fn set_const_key_part(&mut self, key: u32, part: u32) {
        if part == FT_KEYPART {
            return;
        }
        let key = key as usize;
        if self.const_key_parts.len() <= key {
            self.const_key_parts.resize(key + 1, 0);
        }
        self.const_key_parts[key] |= 1 << part;
    }
    /// `range_scan()` as what it is.
    pub fn index_range(&self) -> Option<&crate::range_optimizer::IndexRangeScan> {
        match &self.range_scan.as_ref()?.kind {
            crate::AccessPathKind::IndexRangeScan(scan) => Some(scan),
            _ => None,
        }
    }
    /// `used_index(range_scan())`, whatever kind of range it is.
    pub fn range_key(&self) -> Option<u32> {
        crate::opt_explain::used_index(&self.range_scan.as_ref()?.kind)
    }
    /// The range is `GROUP_INDEX_SKIP_SCAN`.
    pub fn group_scan(&self) -> Option<&crate::range_optimizer::GroupIndexSkipScan> {
        match &self.range_scan.as_ref()?.kind {
            crate::AccessPathKind::GroupIndexSkipScan(scan) => Some(scan),
            _ => None,
        }
    }
    pub fn table(&self) -> TableId {
        self.table.expect("the table is known")
    }
    pub fn pos(&self) -> &Position {
        self.position.as_ref().expect("it has a place in the plan")
    }
    pub fn pos_mut(&mut self) -> &mut Position {
        self.position.as_mut().expect("it has a place in the plan")
    }
    pub fn set_prefix_tables(&mut self, prefix: TableMap, before: TableMap) {
        self.prefix_tables = prefix;
        self.added_tables = prefix & !before;
    }
    pub fn add_prefix_tables(&mut self, tables: TableMap) {
        self.prefix_tables |= tables;
        self.added_tables |= tables;
    }
}

/// `PSEUDO_TABLE_BITS`
pub const PSEUDO_TABLE_BITS: TableMap = INNER_TABLE_BIT | item::OUTER_REF_TABLE_BIT | item::RAND_TABLE_BIT;
