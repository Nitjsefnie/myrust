// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/item.h, sql/item.cc.

use crate::{ItemBase, ItemFunc, Sumfunctype};
use session::Reported;
use std::cell::{Cell, RefCell};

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
        field_index: u16,
    },
    NameConst {
        name: ItemId,
        value: ItemId,
    },
    ValuesColumn(ItemId),
    /// `*` or `t.*` in a select list, before it is expanded.
    Asterisk {
        db: Option<Box<[u8]>>,
        table: Option<Box<[u8]>>,
    },
}

/// `Item_ident`, `Item_field`
#[derive(Clone, Debug, Default)]
pub struct ItemField {
    pub db_name: Option<Box<[u8]>>,
    pub table_name: Option<Box<[u8]>>,
    pub field_name: Box<[u8]>,
    /// Set by resolving.
    pub table: Option<TableId>,
    pub field_index: u16,
    /// The query block it belongs to when that is not the one it stands in.
    pub depended_from: Option<QueryBlockId>,
    /// `item_equal`: the multiple equality it is part of.
    pub item_equal: Option<ItemId>,
}

/// `Item_cond_and`, `Item_cond_or`
#[derive(Clone, Debug)]
pub struct ItemCond {
    pub is_and: bool,
    pub list: Vec<ItemId>,
    pub abort_on_null: bool,
}

/// `Item_ref` and its subclasses.
#[derive(Clone, Debug)]
pub struct ItemRef {
    pub target: ItemId,
    pub kind: RefKind,
    pub depended_from: Option<QueryBlockId>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RefKind {
    /// To an expression of the select list or of GROUP BY.
    Direct,
    /// `Item_view_ref`: to a column of a merged view or derived table. NULL when `first_inner_table` is.
    View { first_inner_table: Option<TableId> },
    /// `Item_outer_ref`
    Outer,
    /// `Item_ref_null_helper`: tells its subquery that it saw a NULL.
    NullHelper(ItemId),
}

/// `Item_sum`. What it has gathered so far is in `state`, whose type belongs to the function.
pub struct ItemSum {
    pub functype: Sumfunctype,
    pub args: Vec<ItemId>,
    pub distinct: bool,
    /// `m_window`: its index in the query block.
    pub window: Option<u32>,
    pub aggr_query_block: Option<QueryBlockId>,
    pub base_query_block: Option<QueryBlockId>,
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
    fn val_int(&self, cx: &mut crate::EvalContext, me: &ItemBase) -> Val<i64>;
    fn val_real(&self, cx: &mut crate::EvalContext, me: &ItemBase) -> Val<f64>;
    fn val_decimal(&self, cx: &mut crate::EvalContext, me: &ItemBase) -> Val<MyDecimal>;
    fn val_str(&self, cx: &mut crate::EvalContext, me: &ItemBase, out: &mut SqlString) -> Val<()>;
    fn as_any(&self) -> &dyn std::any::Any;
    fn boxed_clone(&self) -> Box<dyn SumImpl>;
}

/// `Item_subselect` and its subclasses. The query itself belongs to the crate above.
pub struct ItemSubselect {
    pub query: QueryExpressionId,
    pub kind: SubselectKind,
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
}

/// `Item_param`: a `?`.
pub struct ItemParam {
    pub pos_in_query: u32,
    pub value: RefCell<CachedValue>,
    /// `m_type_pinned`: resolving has settled its type.
    pub type_pinned: bool,
}

/// The arena of a statement.
#[derive(Default)]
pub struct Items {
    items: Vec<Item>,
}

impl Items {
    pub fn add(&mut self, item: Item) -> ItemId {
        self.items.push(item);
        ItemId(self.items.len() as u32 - 1)
    }

    pub fn len(&self) -> u32 {
        self.items.len() as u32
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// Forgets the items an execution added to a prepared statement.
    pub fn truncate(&mut self, len: u32) {
        self.items.truncate(len as usize);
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
