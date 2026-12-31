// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/item.h, sql/item.cc.

use crate::{ItemBase, ItemFunc, Sumfunctype};
use handler::TableShare;
use session::Reported;
use std::cell::{Cell, RefCell};
use std::sync::Arc;
use strings::CharsetInfo;

pub use mysys::my_temporal::{DateVal, DatetimeVal, TimeVal};
pub use mysys::{MyDecimal, MysqlTime};
pub use strings::SqlString;

macro_rules! ids {
    ($($(#[$doc:meta])* $name:ident),* $(,)?) => {$(
        $(#[$doc])*
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
        pub struct $name(pub u32);
    )*};
}
ids! {
    /// An item of the statement.
    ItemId,
    /// A `Table_ref` of the statement: one mention of a table, view or derived table, or a temporary table of the execution.
    TableId,
    /// A place that holds an item and may be given another (`Item **`): what a reference, ORDER BY and `base_ref_items` point to.
    SlotId,
    QueryBlockId,
    QueryExpressionId,
}

/// A value, NULL, or an error that has been reported.
pub type Val<T> = Result<Option<T>, Reported>;

/// `table_map`, with the pseudo tables.
pub type TableMap = u64;
pub const MAX_TABLES: u32 = 61;
pub const INNER_TABLE_BIT: TableMap = 1 << 61;
pub const OUTER_REF_TABLE_BIT: TableMap = 1 << 62;
pub const RAND_TABLE_BIT: TableMap = 1 << 63;

pub struct Item {
    pub base: ItemBase,
    pub kind: ItemKind,
}

/// The classes of items that other code tells apart: MySQL's `Item::Type`, with the subclasses that matter.
pub enum ItemKind {
    Field(ItemField),
    Func(ItemFunc),
    Cond(ItemCond),
    Sum(ItemSum),
    /// `Item_int`, `Item_uint`, `Item_decimal`, `Item_float`, `Item_string`, `Item_time_literal` and the like.
    Literal(Literal),
    Null,
    /// `Item_hex_string`, `Item_bin_string`
    HexBin(SqlString),
    Ref(ItemRef),
    Subselect(ItemSubselect),
    Row(Vec<ItemId>),
    Cache(ItemCache),
    Param(ItemParam),
    /// `Item_default_value`: `DEFAULT(col)`, or a bare `DEFAULT`.
    DefaultValue(Option<ItemId>),
    /// `Item_insert_value`: `VALUES(col)`
    InsertValue(ItemId),
    TypeHolder(ItemId),
    /// `Item_splocal`: a variable of a stored program, by its slot in the frame.
    SpLocal {
        name: Box<[u8]>,
        offset: u32,
    },
    /// `Item_trigger_field`
    TriggerField {
        new_row: bool,
        name: Box<[u8]>,
        field_index: u16,
    },
    NameConst {
        name: ItemId,
        value: ItemId,
    },
    ValuesColumn(ItemId),
    /// `*` or `t.*` in a select list, before it is expanded.
    Asterisk {
        context: u32,
        db: Option<Box<[u8]>>,
        table: Option<Box<[u8]>>,
    },
}

/// `Item_ident`: the names a column or a reference goes by. Those it has in its table stand apart from those the query gives it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ItemIdent {
    pub db_name: Option<Box<[u8]>>,
    pub table_name: Option<Box<[u8]>>,
    pub field_name: Box<[u8]>,
    /// `m_orig_db_name` and the others.
    pub orig_db_name: Option<Box<[u8]>>,
    pub orig_table_name: Option<Box<[u8]>>,
    pub orig_field_name: Option<Box<[u8]>>,
    /// `alias_name_used()`: the table has an alias, so its database is not named.
    pub alias_name_used: bool,
    /// `m_alias_of_expr`: it names an expression of the select list by its alias.
    pub alias_of_expr: bool,
    /// The number of the `Name_resolution_context` it is looked up in, which the crate above keeps.
    pub context: u32,
    /// The query block it belongs to when that is not the one it stands in.
    pub depended_from: Option<QueryBlockId>,
}

/// `Item_field`
#[derive(Clone, Debug, Default)]
pub struct ItemField {
    pub ident: ItemIdent,
    /// `None` until it is resolved.
    pub table: Option<TableId>,
    pub field_index: u16,
    /// The definition of its table, for what is asked of the field without a row (`Items::field_of`).
    pub share: Option<Arc<TableShare>>,
    /// `item_equal`: the multiple equality it is part of.
    pub item_equal: Option<ItemId>,
    pub no_constant_propagation: bool,
    /// Any privilege on the column is enough.
    pub any_privileges: bool,
}

/// `Item_cond_and`, `Item_cond_or`
#[derive(Clone, Debug)]
pub struct ItemCond {
    pub is_and: bool,
    pub list: Vec<ItemId>,
    /// Unknown counts as false here: see `apply_is_true`.
    pub abort_on_null: bool,
}

impl ItemCond {
    pub fn ignore_unknown(&self) -> bool {
        self.abort_on_null
    }
}

/// `Item_ref` and its subclasses.
#[derive(Clone, Debug)]
pub struct ItemRef {
    /// Where the item it refers to stands. `None`: a name of HAVING that is not resolved yet.
    pub target: Option<SlotId>,
    pub kind: RefKind,
    pub ident: ItemIdent,
    /// `Item_outer_ref::in_sum_func`: the aggregate it is an argument of.
    pub in_sum_func: Option<ItemId>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RefKind {
    /// To an expression of the select list or of GROUP BY.
    Direct,
    /// `Item_aggregate_ref`: to an item of the select list that `split_sum_func` has moved there.
    Aggregate,
    /// `Item_view_ref`: to a column of a merged view or derived table. NULL when `first_inner_table` is; `inner_map` is that table's bit.
    View {
        first_inner_table: Option<TableId>,
        inner_map: TableMap,
    },
    /// `Item_outer_ref`
    Outer,
    /// `Item_ref_null_helper`: tells its subquery (`Item_in_subselect`) that it saw a NULL.
    NullHelper(ItemId),
}

/// `Item_sum`. What it has gathered so far is in `state`, whose type belongs to the function.
pub struct ItemSum {
    pub functype: Sumfunctype,
    pub args: Vec<ItemId>,
    pub distinct: bool,
    /// `m_window`: its index in the query block.
    pub window: Option<u32>,
    /// The query block it stands in, and the one it aggregates for; and what resolving notes about its nesting.
    pub base_query_block: Option<QueryBlockId>,
    pub aggr_query_block: Option<QueryBlockId>,
    pub aggr_level: i8,
    pub max_aggr_level: i8,
    pub max_sum_func_level: i8,
    pub in_sum_func: Option<ItemId>,
    /// `make_const`: its value is known before the execution.
    pub forced_const: bool,
    pub allow_group_via_temp_table: bool,
    pub imp: Box<dyn SumImpl>,
}

/// What an aggregate or window function does: `Item_sum_…`.
pub trait SumImpl: Send {
    fn func_name(&self) -> &'static str;
    fn resolve_type(
        &mut self,
        cx: &mut crate::ResolveContext,
        me: &mut ItemBase,
        args: &mut [ItemId],
    ) -> Result<(), Reported>;
    /// Forgets the group.
    fn clear(&self);
    /// Takes in one row.
    fn add(&self, cx: &mut crate::EvalContext, me: &ItemBase, args: &[ItemId]) -> Result<(), Reported>;
    /// The value of the group, in the type of the result.
    fn value(&self, cx: &mut crate::EvalContext, me: &ItemBase) -> Result<CachedValue, Reported>;
    /// `Item_sum::print`, with what follows `OVER` from the crate above.
    fn print(&self, p: &mut crate::Printer, me: &ItemSum) {
        p.text(self.func_name());
        p.text(if me.distinct { "(distinct " } else { "(" });
        p.args(&me.args);
        p.text(")");
        if let Some(window) = me.window {
            p.text(" OVER ");
            if let Some(services) = p.services {
                services.print_window(p, window);
            }
        }
    }
    /// `eq_specific`
    fn eq_specific(&self, _other: &dyn SumImpl) -> bool {
        true
    }
    /// `keep_field_type`: it is of the type of the column it takes, ENUM and SET included.
    fn keep_field_type(&self) -> bool {
        false
    }
    fn as_any(&self) -> &dyn std::any::Any;
    fn boxed_clone(&self) -> Box<dyn SumImpl>;
}

/// `Item_subselect` and its subclasses. The query itself belongs to the crate above.
pub struct ItemSubselect {
    pub query: QueryExpressionId,
    pub kind: SubselectKind,
    /// `apply_is_true`: unknown counts as false.
    pub is_top_level: bool,
    /// How many columns the query has, once it is resolved.
    pub columns: u32,
    /// The values of the row found (`Item_singlerow_subselect::row`).
    pub row: RefCell<Vec<CachedValue>>,
    /// It has been executed and need not be again while the outer row's values it depends on are the same.
    pub assigned: Cell<bool>,
    /// `was_null`: a NULL stood among the rows compared.
    pub was_null: Cell<bool>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SubselectKind {
    /// `Item_singlerow_subselect`
    SingleRow,
    /// `Item_exists_subselect`
    Exists { negated: bool },
    /// `Item_in_subselect`
    In { left: ItemId, negated: bool },
    /// `Item_allany_subselect`: `op` is a comparison.
    AllAny {
        left: ItemId,
        op: crate::Functype,
        all: bool,
    },
}

/// `Item_cache`: the value of another item, kept.
pub struct ItemCache {
    pub example: ItemId,
    pub value: RefCell<Option<CachedValue>>,
}

/// A value held in the type its item is computed in.
#[derive(Clone, Debug)]
pub enum CachedValue {
    Null,
    /// Signed or not as the item says.
    Int(i64),
    Real(f64),
    Decimal(MyDecimal),
    String(SqlString),
    Date(DateVal),
    Time(TimeVal),
    Datetime(DatetimeVal),
}

/// A literal of the statement, or a constant that stands for one.
#[derive(Clone, Debug)]
pub struct Literal {
    pub value: CachedValue,
    /// `Item_float::presentation`: the number as it was written.
    pub presentation: Option<Box<[u8]>>,
    /// `Item_string::is_cs_specified`: it has an introducer (`_latin1'a'`).
    pub cs_specified: bool,
    /// A date or time written with its type (`DATE'2020-01-01'`), which MySQL has functions for; not one the server made of a string.
    pub typed: bool,
    /// `Item_int_with_ref`, `Item_datetime_with_ref`: the constant that was converted to the type of the column it is compared with.
    pub converted_from: Option<ItemId>,
}

/// `Item_param`: a `?`. See `param.rs`.
pub struct ItemParam {
    pub pos_in_query: u32,
    /// What it holds, in the type it was given in (`data_type_actual`). `None`: nothing yet (`NO_VALUE`).
    pub value: RefCell<Option<CachedValue>>,
    pub unsigned_actual: Cell<bool>,
    /// `m_collation_source`: what a string arrives in; `m_collation_actual`: what it is converted to.
    pub collation_source: Cell<&'static CharsetInfo>,
    pub collation_actual: Cell<&'static CharsetInfo>,
    /// `m_type_pinned`: resolving has settled its type, and another needs no new preparation.
    pub type_pinned: bool,
    /// `m_type_inherited`
    pub type_inherited: bool,
}

/// The arena of a statement.
#[derive(Default)]
pub struct Items {
    items: Vec<Item>,
    slots: Vec<ItemId>,
}

impl Items {
    pub fn add(&mut self, item: Item) -> ItemId {
        self.items.push(item);
        ItemId(self.items.len() as u32 - 1)
    }

    pub fn add_slot(&mut self, item: ItemId) -> SlotId {
        self.slots.push(item);
        SlotId(self.slots.len() as u32 - 1)
    }

    /// `n` slots in a row, of which this is the first. Each holds `item` until it is given another.
    pub fn add_slots(&mut self, n: u32, item: ItemId) -> SlotId {
        let first = self.slots.len();
        self.slots.resize(first + n as usize, item);
        SlotId(first as u32)
    }

    #[inline]
    pub fn slot(&self, slot: SlotId) -> ItemId {
        self.slots[slot.0 as usize]
    }

    pub fn set_slot(&mut self, slot: SlotId, item: ItemId) {
        self.slots[slot.0 as usize] = item;
    }

    pub fn len(&self) -> u32 {
        self.items.len() as u32
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// Takes the last item back out of the arena, to be put elsewhere.
    pub(crate) fn take(&mut self, id: ItemId) -> Item {
        assert_eq!(id.0 + 1, self.len(), "only the last item can be taken");
        self.items.pop().expect("just asked")
    }

    /// Forgets the items an execution added to a prepared statement.
    pub fn truncate(&mut self, len: u32) {
        self.items.truncate(len as usize);
    }

    /// `ref_item()`: what a resolved reference refers to.
    #[inline]
    pub fn ref_item(&self, r: &ItemRef) -> ItemId {
        self.slot(r.target.expect("the reference is resolved"))
    }

    /// Works on an item while the others can be changed too. Its place holds a NULL meanwhile.
    pub fn with<R>(&mut self, id: ItemId, f: impl FnOnce(&mut Item, &mut Items) -> R) -> R {
        let base = self[id].base.clone();
        let mut item = std::mem::replace(
            &mut self[id],
            Item {
                base,
                kind: ItemKind::Null,
            },
        );
        let result = f(&mut item, self);
        self[id] = item;
        result
    }
}

impl Item {
    /// `Item_field(context, db, table, field)`: a column by its name, not resolved.
    pub fn field(ident: ItemIdent) -> Item {
        let mut base = ItemBase::default();
        base.collation.derivation = crate::Derivation::Implicit;
        base.item_name.name = Some(ident.field_name.clone());
        Item {
            base,
            kind: ItemKind::Field(ItemField {
                ident,
                ..Default::default()
            }),
        }
    }
}

impl ItemSum {
    /// `Item_sum(…)`: not resolved.
    pub fn new(
        imp: Box<dyn SumImpl>,
        functype: Sumfunctype,
        args: Vec<ItemId>,
        distinct: bool,
        window: Option<u32>,
    ) -> ItemSum {
        ItemSum {
            functype,
            args,
            distinct,
            window,
            base_query_block: None,
            aggr_query_block: None,
            aggr_level: -1,
            max_aggr_level: -1,
            max_sum_func_level: -1,
            in_sum_func: None,
            forced_const: false,
            allow_group_via_temp_table: !distinct,
            imp,
        }
    }
}

impl std::ops::Index<ItemId> for Items {
    type Output = Item;
    #[inline]
    fn index(&self, id: ItemId) -> &Item {
        &self.items[id.0 as usize]
    }
}

impl std::ops::IndexMut<ItemId> for Items {
    #[inline]
    fn index_mut(&mut self, id: ItemId) -> &mut Item {
        &mut self.items[id.0 as usize]
    }
}
