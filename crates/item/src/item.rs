// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/item.h, sql/item.cc.

use crate::{ItemBase, ItemFunc, ItemSubselect, Sumfunctype};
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
    ItemId,
    /// A `Table_ref`, or a temporary table of the execution.
    TableId,
    /// `Item **`: what a reference, ORDER BY and `base_ref_items` point to.
    SlotId,
    QueryBlockId,
    QueryExpressionId,
}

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

/// `Item::Type`, with the subclasses that other code tells apart.
pub enum ItemKind {
    Field(ItemField),
    Func(ItemFunc),
    Cond(ItemCond),
    Sum(ItemSum),
    /// `Item_int`, `Item_uint`, `Item_decimal`, `Item_float`, `Item_string`, `Item_time_literal`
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
    /// `Item_insert_value`
    InsertValue(ItemId),
    TypeHolder(ItemId),
    /// `Item_splocal`: a variable of a stored program.
    SpLocal {
        name: Box<[u8]>,
        offset: u32,
    },
    /// `Item_case_expr`: the `x` of `CASE x`.
    CaseExpr {
        id: u32,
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

/// `Item_ident`. The names of its table stand apart from those the query gives it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ItemIdent {
    pub db_name: Option<Arc<[u8]>>,
    pub table_name: Option<Arc<[u8]>>,
    pub field_name: Arc<[u8]>,
    pub orig_db_name: Option<Arc<[u8]>>,
    pub orig_table_name: Option<Arc<[u8]>>,
    pub orig_field_name: Option<Arc<[u8]>>,
    /// The table has an alias, so its database is not named.
    pub alias_name_used: bool,
    /// It names an expression of the select list.
    pub alias_of_expr: bool,
    pub context: u32,
    /// The query block around its own that it belongs to.
    pub depended_from: Option<QueryBlockId>,
}

/// `Item_field`
#[derive(Clone, Debug, Default)]
pub struct ItemField {
    pub ident: ItemIdent,
    pub table: Option<TableId>,
    pub field_index: u16,
    /// For `Items::field_of`.
    pub share: Option<Arc<TableShare>>,
    pub item_equal: Option<ItemId>,
    pub no_constant_propagation: bool,
    pub any_privileges: bool,
}

/// `Item_cond_and`, `Item_cond_or`
#[derive(Clone, Debug)]
pub struct ItemCond {
    pub is_and: bool,
    pub list: Vec<ItemId>,
    /// Unknown counts as false.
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
    /// `None`: a name of HAVING that is not resolved yet.
    pub target: Option<SlotId>,
    pub kind: RefKind,
    pub ident: ItemIdent,
    /// The aggregate it is an argument of.
    pub in_sum_func: Option<ItemId>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RefKind {
    Direct,
    /// `Item_aggregate_ref`: to what `split_sum_func` has moved.
    Aggregate,
    /// `Item_view_ref`: NULL when the row of `first_inner_table`, whose bit is `inner_map`, is.
    View {
        first_inner_table: Option<TableId>,
        inner_map: TableMap,
    },
    /// `Item_outer_ref`
    Outer,
    /// `Item_ref_null_helper`: tells its `Item_in_subselect` of a NULL.
    NullHelper(ItemId),
}

/// `Item_sum`; `imp` is what it has gathered.
pub struct ItemSum {
    pub functype: Sumfunctype,
    pub args: Vec<ItemId>,
    pub distinct: bool,
    pub window: Option<u32>,
    /// The query block it stands in, and the one it aggregates for.
    pub base_query_block: Option<QueryBlockId>,
    pub aggr_query_block: Option<QueryBlockId>,
    pub aggr_level: i8,
    pub max_aggr_level: i8,
    pub max_sum_func_level: i8,
    pub in_sum_func: Option<ItemId>,
    /// The tables whose rows it takes (`add_used_tables_for_aggr_func`).
    pub aggr_tables: TableMap,
    pub forced_const: bool,
    pub allow_group_via_temp_table: bool,
    /// The value of a group that was put aside; it counts before `imp`.
    pub held: RefCell<Option<Box<crate::HeldValue>>>,
    pub imp: Box<dyn crate::SumImpl>,
}

/// `Item_cache`: the value of another item, kept.
pub struct ItemCache {
    pub example: ItemId,
    pub value: RefCell<Option<CachedValue>>,
}

#[derive(Clone, Debug)]
pub enum CachedValue {
    Null,
    Int(i64),
    Real(f64),
    Decimal(MyDecimal),
    String(SqlString),
    Date(DateVal),
    Time(TimeVal),
    Datetime(DatetimeVal),
    Json(Arc<json::JsonDom>),
}

#[derive(Clone, Debug)]
pub struct Literal {
    pub value: CachedValue,
    /// The number as it was written.
    pub presentation: Option<Box<[u8]>>,
    /// It has an introducer (`_latin1'a'`).
    pub cs_specified: bool,
    /// It was written with its type (`DATE'2020-01-01'`).
    pub typed: bool,
    /// `Item_int_with_ref`, `Item_datetime_with_ref`: what was converted to the type of a column.
    pub converted_from: Option<ItemId>,
}

/// `Item_param`: a `?`. See `param.rs`.
pub struct ItemParam {
    pub pos_in_query: u32,
    /// In the type it was given in. `None`: nothing yet.
    pub value: RefCell<Option<CachedValue>>,
    pub unsigned_actual: Cell<bool>,
    /// What a string arrives in, and what it is converted to.
    pub collation_source: Cell<&'static CharsetInfo>,
    pub collation_actual: Cell<&'static CharsetInfo>,
    /// Another type needs no new preparation.
    pub type_pinned: bool,
    /// A string for a JSON argument is no document.
    pub json_as_scalar: bool,
    pub type_inherited: bool,
}

#[derive(Default)]
pub struct Items {
    items: Vec<Item>,
    slots: Vec<Cell<ItemId>>,
}

impl Items {
    pub fn add(&mut self, item: Item) -> ItemId {
        if self.items.is_empty() {
            self.items.reserve(16);
        }
        self.items.push(item);
        ItemId(self.items.len() as u32 - 1)
    }

    /// Room for as many more, so that those that are there do not move each time.
    pub fn reserve(&mut self, additional: usize) {
        self.items.reserve(additional);
    }

    pub fn add_slot(&mut self, item: ItemId) -> SlotId {
        self.slots.push(Cell::new(item));
        SlotId(self.slots.len() as u32 - 1)
    }

    /// `n` slots in a row, of which this is the first.
    pub fn add_slots(&mut self, n: u32, item: ItemId) -> SlotId {
        let first = self.slots.len();
        self.slots.resize(first + n as usize, Cell::new(item));
        SlotId(first as u32)
    }

    #[inline]
    pub fn slot(&self, slot: SlotId) -> ItemId {
        self.slots[slot.0 as usize].get()
    }

    /// Also while a statement runs: see `RefSlices`.
    pub fn set_slot(&self, slot: SlotId, item: ItemId) {
        self.slots[slot.0 as usize].set(item);
    }

    pub fn len(&self) -> u32 {
        self.items.len() as u32
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// Takes the last item back out.
    pub(crate) fn take(&mut self, id: ItemId) -> Item {
        assert_eq!(id.0 + 1, self.len(), "only the last item can be taken");
        self.items.pop().expect("just asked")
    }

    /// Forgets the items an execution added to a prepared statement.
    pub fn truncate(&mut self, len: u32) {
        self.items.truncate(len as usize);
    }

    #[inline]
    pub fn ref_item(&self, r: &ItemRef) -> ItemId {
        self.slot(r.target.expect("the reference is resolved"))
    }

    /// Works on an item, whose place holds a NULL meanwhile.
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
    /// A column by its name, not resolved.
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
