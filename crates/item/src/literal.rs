// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/item.h, sql/item.cc.

//! Literals: how they are made from the text of a statement.

use crate::*;
use handler::FieldType;
use mysys::my_decimal::*;
use strings::CharsetInfo;

impl Item {
    pub(crate) fn literal(base: ItemBase, value: CachedValue) -> Item {
        Item {
            base: ItemBase { fixed: true, ..base },
            kind: ItemKind::Literal(Literal {
                value,
                presentation: None,
                cs_specified: false,
                typed: false,
                converted_from: None,
            }),
        }
    }

    /// `Item_int(str, length)`, `Item_uint`: digits as they stand in the statement.
    pub fn int_literal(text: &[u8], unsigned_flag: bool) -> Item {
        let mysys::my_strtoll10::Strtoll10 { value, end, .. } = mysys::my_strtoll10::my_strtoll10(text);
        let mut item = Item::int(value, false, end as u32);
        item.base.unsigned_flag = unsigned_flag;
        item.base.item_name.name = Some(text[..end].into());
        item
    }

    /// `Item_num::neg`: a literal with a minus before it, where that is part of the literal.
    pub fn negated_literal(mut self) -> Item {
        self.base.max_length += 1;
        let ItemKind::Literal(l) = &mut self.kind else {
            unreachable!("only a number has a sign");
        };
        l.presentation = None;
        match &mut l.value {
            CachedValue::Int(v) if self.base.unsigned_flag => {
                let mut value = MyDecimal::from(*v as u64);
                my_decimal_neg(&mut value);
                return Item::decimal(value);
            }
            CachedValue::Int(v) => *v = v.wrapping_neg(),
            CachedValue::Real(v) => *v = -*v,
            CachedValue::Decimal(v) => {
                my_decimal_neg(v);
                self.base.unsigned_flag = !v.sign;
            }
            _ => unreachable!("only a number has a sign"),
        }
        self
    }

    /// `Item_int(value, length)`
    pub fn int(value: i64, unsigned_flag: bool, length: u32) -> Item {
        let mut base = ItemBase::default();
        // `set_max_size`: room for a sign.
        let sign = !unsigned_flag && value >= 0;
        base.set_data_type_int(FieldType::Longlong, unsigned_flag, length + sign as u32);
        Item::literal(base, CachedValue::Int(value))
    }

    /// `Item_func_true`, `Item_func_false`
    pub fn bool(value: bool) -> Item {
        let mut item = Item::int(value as i64, false, 1);
        item.base.set_data_type_bool();
        item.typed()
    }

    fn typed(mut self) -> Item {
        if let ItemKind::Literal(l) = &mut self.kind {
            l.typed = true;
        }
        self
    }

    /// `Item_date_literal`, `Item_time_literal`, `Item_datetime_literal`
    pub fn temporal_literal(value: CachedValue, decimals: u8) -> Item {
        let mut base = ItemBase::default();
        match value {
            CachedValue::Date(_) => base.set_data_type_date(),
            CachedValue::Time(_) => base.set_data_type_time(decimals),
            _ => base.set_data_type_datetime(decimals),
        }
        Item::literal(base, value).typed()
    }

    pub fn null() -> Item {
        let mut base = ItemBase::default();
        base.set_data_type_null();
        base.item_name.name = Some(b"NULL"[..].into());
        base.fixed = true;
        Item {
            base,
            kind: ItemKind::Null,
        }
    }

    /// `Item_decimal(str)`: a number with a point.
    pub fn decimal_literal(text: &[u8]) -> Item {
        let mut value = MyDecimal::default();
        str2my_decimal(&mut (), mysys::decimal::E_DEC_FATAL_ERROR, text, &mut value);
        let mut item = Item::decimal(value);
        item.base.item_name.name = Some(text.into());
        item
    }

    pub fn decimal(value: MyDecimal) -> Item {
        let mut base = ItemBase::default();
        base.set_data_type_decimal((value.intg + value.frac) as u32, value.frac as u8);
        Item::literal(base, CachedValue::Decimal(value))
    }

    /// `Item_float(str)`: a number with an exponent. `None`: it is beyond a double (`ER_ILLEGAL_VALUE_FOR_TYPE`).
    pub fn float_literal(text: &[u8]) -> Option<Item> {
        let parsed = mysys::dtoa::my_strtod(text);
        if parsed.overflow {
            return None;
        }
        let mut item = Item::float(parsed.value, nr_of_decimals(text), text.len() as u32);
        item.base.item_name.name = Some(text.into());
        if let ItemKind::Literal(l) = &mut item.kind {
            l.presentation = Some(text.into());
        }
        Some(item)
    }

    pub fn float(value: f64, decimals: u8, length: u32) -> Item {
        let mut base = ItemBase::default();
        base.set_data_type_double();
        base.decimals = decimals;
        base.max_length = length;
        Item::literal(base, CachedValue::Real(value))
    }

    /// `Item_string`; named after its value.
    pub fn string(value: Vec<u8>, cs: &'static CharsetInfo, derivation: Derivation) -> Item {
        let mut base = ItemBase {
            collation: DTCollation::new(cs, derivation),
            ..Default::default()
        };
        base.set_data_type_string_32(cs.numchars(&value) as u32);
        base.decimals = DECIMAL_NOT_SPECIFIED;
        let start = value.iter().position(|&c| cs.isgraph(c)).unwrap_or(value.len());
        let mut name = SqlString::default();
        name.copy_converted(&value[start..], cs, strings::my_charset_utf8mb3_general_ci);
        base.item_name.set(name.as_bytes());
        Item::literal(base, CachedValue::String(SqlString::from_vec(value, cs)))
    }

    /// `Item_hex_string`
    pub fn hex(digits: &[u8]) -> Item {
        let mut item = Item::bytes(make_hex_str(digits));
        item.base.unsigned_flag = true;
        item
    }

    /// `Item_bin_string`: unlike a hexadecimal one it is signed as a number.
    pub fn bin(digits: &[u8]) -> Item {
        Item::bytes(make_bin_str(digits))
    }

    fn bytes(value: Vec<u8>) -> Item {
        let base = ItemBase {
            data_type: FieldType::Varchar,
            max_length: value.len() as u32,
            fixed: true,
            ..Default::default()
        };
        Item {
            base,
            kind: ItemKind::HexBin(SqlString::from_vec(value, my_charset_bin)),
        }
    }
}

/// `Item_hex_string::make_hex_str`: hexadecimal digits as bytes; an odd number has a leading zero.
fn make_hex_str(digits: &[u8]) -> Vec<u8> {
    let value = |d: u8| (d as char).to_digit(16).unwrap_or(0) as u8;
    digits
        .rchunks(2)
        .rev()
        .map(|c| c.iter().fold(0, |v, &d| v << 4 | value(d)))
        .collect()
}

/// `Item_bin_string::make_bin_str`
fn make_bin_str(digits: &[u8]) -> Vec<u8> {
    let byte = |c: &[u8]| c.iter().fold(0, |v, &d| v << 1 | (d == b'1') as u8);
    digits.rchunks(8).rev().map(byte).collect()
}

fn nr_of_decimals(text: &[u8]) -> u8 {
    let Some(point) = text.iter().position(|&c| matches!(c, b'.' | b'e' | b'E')) else {
        return 0;
    };
    let fraction = &text[point + 1..];
    let digits = fraction.iter().take_while(|c| c.is_ascii_digit()).count();
    if text[point] != b'.' || matches!(fraction.get(digits), Some(b'e' | b'E')) {
        return DECIMAL_NOT_SPECIFIED;
    }
    digits as u8
}

impl Items {
    /// The value of an item as a constant in its place, with its type and name.
    pub fn add_value(&mut self, of: ItemId, value: CachedValue) -> ItemId {
        let name = self[of].base.item_name.clone();
        if matches!(value, CachedValue::Null) {
            let mut null = Item::null();
            null.base.item_name = name;
            return self.add(null);
        }
        let base = ItemBase {
            used_tables: 0,
            nullable: false,
            hidden: false,
            fixed: true,
            accum_properties: 0,
            ..self[of].base.clone()
        };
        self.add(Item::literal(base, value))
    }

    /// `clone_item`: of a constant that has its value already.
    pub fn clone_constant(&mut self, id: ItemId) -> Option<ItemId> {
        let base = self[id].base.clone();
        let kind = match &self[id].kind {
            ItemKind::Literal(l) => ItemKind::Literal(l.clone()),
            ItemKind::Null => ItemKind::Null,
            ItemKind::HexBin(s) => ItemKind::HexBin(s.clone()),
            _ => return None,
        };
        Some(self.add(Item { base, kind }))
    }
}
