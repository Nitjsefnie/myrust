// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/item.h, sql/item.cc.

//! Literals: how they are made from the text of a statement, and how items are written back as text (`print`).

use crate::*;
use handler::FieldType;
use mysys::my_decimal::*;
use strings::CharsetInfo;

// `enum_query_type`
pub const QT_ORDINARY: u32 = 0;
pub const QT_TO_SYSTEM_CHARSET: u32 = 1 << 0;
pub const QT_WITHOUT_INTRODUCERS: u32 = 1 << 1;
pub const QT_FORCE_INTRODUCERS: u32 = 1 << 2;
pub const QT_SHOW_SELECT_NUMBER: u32 = 1 << 3;
pub const QT_NO_DEFAULT_DB: u32 = 1 << 4;
pub const QT_DERIVED_TABLE_ONLY_ALIAS: u32 = 1 << 5;
pub const QT_TO_ARGUMENT_CHARSET: u32 = 1 << 6;
pub const QT_NO_DB: u32 = 1 << 7;
pub const QT_NO_TABLE: u32 = 1 << 8;
pub const QT_NORMALIZED_FORMAT: u32 = 1 << 9;
pub const QT_NO_DATA_EXPANSION: u32 = 1 << 10;
pub const QT_IGNORE_QB_NAME: u32 = 1 << 11;
pub const QT_ONLY_QB_NAME: u32 = 1 << 12;
pub const QT_SUBSELECT_AS_ONLY_SELECT_NUMBER: u32 = 1 << 13;
pub const QT_HIDE_ROLLUP_FUNCTIONS: u32 = 1 << 14;

impl Item {
    fn literal(base: ItemBase, value: CachedValue) -> Item {
        Item {
            base: ItemBase { fixed: true, ..base },
            kind: ItemKind::Literal(Literal {
                value,
                presentation: None,
                cs_specified: false,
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

    /// `Item_int(value, length)`
    pub fn int(value: i64, unsigned_flag: bool, length: u32) -> Item {
        let mut base = ItemBase::default();
        // `set_max_size`: room for a sign.
        let sign = !unsigned_flag && value >= 0;
        base.set_data_type_int(FieldType::Longlong, unsigned_flag, length + sign as u32);
        Item::literal(base, CachedValue::Int(value))
    }

    /// `Item_func_true`, `Item_func_false`: named as they are printed.
    pub fn bool(value: bool) -> Item {
        let mut item = Item::int(value as i64, false, 1);
        item.base.set_data_type_bool();
        item.base.item_name.name = Some((if value { &b"true"[..] } else { b"false" }).into());
        item
    }

    pub fn null() -> Item {
        let mut base = ItemBase::default();
        base.set_data_type_null();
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

    /// `Item_string`
    pub fn string(value: Vec<u8>, cs: &'static CharsetInfo, derivation: Derivation) -> Item {
        let mut base = ItemBase {
            collation: DTCollation::new(cs, derivation),
            ..Default::default()
        };
        base.set_data_type_string_32(cs.numchars(&value) as u32);
        base.decimals = DECIMAL_NOT_SPECIFIED;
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
    /// `Item::print`; `query_type` is `QT_…`.
    pub fn print(&self, id: ItemId, out: &mut Vec<u8>, query_type: u32) {
        let Item { base, kind } = &self[id];
        let normalized = query_type & QT_NORMALIZED_FORMAT != 0;
        match kind {
            ItemKind::Func(f) => f.imp.print(self, &f.args, out, query_type),
            ItemKind::Ref(r) => self.print(r.target, out, query_type),
            ItemKind::Literal(_) | ItemKind::HexBin(_) if normalized => out.push(b'?'),
            ItemKind::Literal(l) => print_literal(l, base, out, query_type),
            ItemKind::HexBin(s) if s.is_empty() => out.extend_from_slice(b"X''"),
            ItemKind::HexBin(s) => {
                out.extend_from_slice(b"0x");
                s.as_bytes().iter().for_each(|b| out.extend(format!("{b:02x}").bytes()));
            }
            ItemKind::Null => out.extend_from_slice(if normalized { b"?" } else { b"NULL" }),
            _ => todo!("sql/item.cc: print"),
        }
    }
}

fn print_literal(l: &Literal, base: &ItemBase, out: &mut Vec<u8>, query_type: u32) {
    match &l.value {
        CachedValue::Null => out.extend_from_slice(b"NULL"),
        CachedValue::Int(_) if base.item_name.is("TRUE") || base.item_name.is("FALSE") => {
            out.extend_from_slice(base.item_name.as_bytes());
        }
        CachedValue::Int(v) if base.unsigned_flag => out.extend((*v as u64).to_string().bytes()),
        CachedValue::Int(v) => out.extend(v.to_string().bytes()),
        CachedValue::Decimal(v) => {
            let mut s = SqlString::default();
            strings::my_decimal2string(&mut (), mysys::decimal::E_DEC_FATAL_ERROR, v, 0, 0, &mut s);
            out.extend_from_slice(s.as_bytes());
        }
        CachedValue::Real(v) => match &l.presentation {
            Some(text) => out.extend_from_slice(text),
            None => {
                let mut s = SqlString::default();
                s.set_real(*v, base.decimals as u32, my_charset_bin);
                out.extend_from_slice(s.as_bytes());
            }
        },
        CachedValue::String(s) => {
            let introducer =
                query_type & QT_FORCE_INTRODUCERS != 0 || query_type & QT_WITHOUT_INTRODUCERS == 0 && l.cs_specified;
            if introducer {
                out.push(b'_');
                out.extend_from_slice(base.collation.collation.csname.as_bytes());
            }
            out.push(b'\'');
            // Where the text is wanted in another character set it is the one of the system, which `out` is in.
            if query_type & QT_TO_SYSTEM_CHARSET != 0 && introducer {
                out.extend_from_slice(
                    session::sql_time::ErrConvString::from_bytes(s.as_bytes(), my_charset_bin).as_bytes(),
                );
            } else if query_type & (QT_TO_SYSTEM_CHARSET | QT_TO_ARGUMENT_CHARSET) != 0 && !introducer {
                let mut converted = SqlString::default();
                converted.copy_converted(s.as_bytes(), s.charset(), strings::my_charset_utf8mb3_general_ci);
                converted.print(out);
            } else {
                s.print(out);
            }
            out.push(b'\'');
        }
        CachedValue::Date(_) | CachedValue::Time(_) | CachedValue::Datetime(_) => {
            todo!("sql/item_timefunc.cc: Item_datetime_literal::print")
        }
    }
}
