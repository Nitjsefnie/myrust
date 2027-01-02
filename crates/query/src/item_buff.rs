// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/item_buff.cc.

//! The last value of an expression, to see where another group begins.

use handler::{FieldType, ItemResult};
use item::{Buf, CachedValue, EvalContext, ItemId, MyDecimal};
use json::JsonRef;
use mysys::my_decimal::my_decimal_cmp;
use session::Reported;
use std::sync::Arc;

/// `Cached_item` and its subclasses. At first it holds NULL.
pub struct CachedItem {
    pub item: ItemId,
    value: CachedValue,
}

impl CachedItem {
    /// `new_Cached_item`
    pub fn new(item: ItemId) -> CachedItem {
        CachedItem {
            item,
            value: CachedValue::Null,
        }
    }

    /// `cmp`: takes the value of now, and tells whether it is another one.
    pub fn cmp(&mut self, cx: &mut EvalContext) -> Result<bool, Reported> {
        let items = cx.items;
        let item = &items[self.item];
        let base = &item.base;
        let new = match (item.result_type(), base.data_type) {
            (ItemResult::String, FieldType::Time) => cx.val_time(self.item)?.map(CachedValue::Time),
            (ItemResult::String, FieldType::Date) => cx.val_date(self.item, 0)?.map(CachedValue::Date),
            (ItemResult::String, FieldType::Datetime | FieldType::Timestamp) => {
                cx.val_date_temporal(self.item)?.map(CachedValue::Int)
            }
            (ItemResult::String, FieldType::Json) => {
                let mut buf = Buf::new();
                match (cx.val_json(self.item, &mut buf)?, &self.value) {
                    (None, _) => None,
                    (Some(new), CachedValue::Json(old)) if new.get().compare(JsonRef::Dom(old), None).is_eq() => {
                        return Ok(false);
                    }
                    (Some(new), _) => Some(CachedValue::Json(Arc::new(cx.into_dom(new)?))),
                }
            }
            (ItemResult::String, _) => {
                let mut text = Buf::new();
                if cx.val_str(self.item, &mut text)?.is_none() {
                    None
                } else {
                    let cs = base.collation.collation;
                    match &mut self.value {
                        CachedValue::String(old) if strings::sortcmp(old, &text, cs) == 0 => return Ok(false),
                        CachedValue::String(old) => old.copy_from(text.as_bytes(), text.charset()),
                        _ => self.value = CachedValue::String(text.take()),
                    }
                    return Ok(true);
                }
            }
            (ItemResult::Int, _) => cx.val_int(self.item)?.map(CachedValue::Int),
            (ItemResult::Real, _) => cx.val_real(self.item)?.map(CachedValue::Real),
            (ItemResult::Decimal, _) => cx.val_decimal(self.item)?.map(|v: MyDecimal| {
                CachedValue::Decimal(if v.frac > base.decimals as i32 {
                    cx.round_decimal(&v, base.decimals)
                } else {
                    v
                })
            }),
            (ItemResult::Row, _) => unreachable!("a group is made by single values"),
        };
        let new = new.unwrap_or(CachedValue::Null);
        let same = match (&self.value, &new) {
            (CachedValue::Null, CachedValue::Null) => true,
            (CachedValue::Int(a), CachedValue::Int(b)) => a == b,
            (CachedValue::Real(a), CachedValue::Real(b)) => a == b,
            (CachedValue::Decimal(a), CachedValue::Decimal(b)) => my_decimal_cmp(a, b).is_eq(),
            (CachedValue::Time(a), CachedValue::Time(b)) => a.for_comparison() == b.for_comparison(),
            (CachedValue::Date(a), CachedValue::Date(b)) => a.for_comparison() == b.for_comparison(),
            _ => false,
        };
        if !same {
            self.value = new;
        }
        Ok(!same)
    }
}

/// `update_item_cache_if_changed`: the first of them that has another value, or none.
pub fn update_item_cache_if_changed(list: &mut [CachedItem], cx: &mut EvalContext) -> Result<Option<usize>, Reported> {
    let mut first = None;
    // From the last on, as MySQL's list has them.
    for (i, cached) in list.iter_mut().enumerate().rev() {
        if cached.cmp(cx)? {
            first = Some(i);
        }
    }
    Ok(first)
}
