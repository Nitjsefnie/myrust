// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/field.cc (field_types_merge_rules, field_types_result_type).

//! The type of a column that holds the values of two others, as UNION, CASE and COALESCE make one.

use crate::{FieldType, ItemResult};

/// `field_type2index`: `Vector` follows `Bit`, and the types from there on are without a gap.
fn field_type2index(t: FieldType) -> usize {
    let n = t.real_type_to_type() as usize;
    if n <= FieldType::Bit as usize {
        n
    } else {
        n - (242 - 17)
    }
}

#[rustfmt::skip]
static FIELD_TYPES_MERGE_RULES: [[FieldType; 31]; 31] = {
    use FieldType::{Bit, Blob as Blo, Bool as Boo, Datetime as Dtm, Decimal as Dec, Double as Dbl, Enum as Enu, Float as Flt, Geometry as Geo, Int24 as I24, Invalid as Nix, Json as Jso, Long as Lng, LongBlob as LBl, Longlong as Big, MediumBlob as MBl, Newdate as Dat, Newdecimal as Num, Null as Nul, Set, Short as Sho, String as Str, Time as Tim, Timestamp as Tsp, Tiny as Tin, TinyBlob as TBl, Varchar as Vch, Vector as Vec, Year as Yea};
    [
        [Num, Num, Num, Num, Dbl, Dbl, Num, Vch, Dec, Dec, Vch, Vch, Vch, Vch, Vch, Vch, Num, Nix, Nix, Dec, Vch, Num, Vch, Vch, TBl, MBl, LBl, Blo, Vch, Str, Vch], // Decimal
        [Num, Tin, Sho, Lng, Flt, Dbl, Tin, Vch, Big, I24, Vch, Vch, Vch, Sho, Vch, Vch, Big, Nix, Nix, Tin, Vch, Num, Vch, Vch, TBl, MBl, LBl, Blo, Vch, Str, Vch], // Tiny
        [Num, Sho, Sho, Lng, Flt, Dbl, Sho, Vch, Big, I24, Vch, Vch, Vch, Sho, Vch, Vch, Big, Nix, Nix, Sho, Vch, Num, Vch, Vch, TBl, MBl, LBl, Blo, Vch, Str, Vch], // Short
        [Num, Lng, Lng, Lng, Dbl, Dbl, Lng, Vch, Big, Lng, Vch, Vch, Vch, Lng, Vch, Vch, Big, Nix, Nix, Lng, Vch, Num, Vch, Vch, TBl, MBl, LBl, Blo, Vch, Str, Vch], // Long
        [Dbl, Flt, Flt, Dbl, Flt, Dbl, Flt, Vch, Flt, Flt, Vch, Vch, Vch, Flt, Vch, Vch, Dbl, Nix, Nix, Flt, Vch, Dbl, Vch, Vch, TBl, MBl, LBl, Blo, Vch, Str, Vch], // Float
        [Dbl, Dbl, Dbl, Dbl, Dbl, Dbl, Dbl, Vch, Dbl, Dbl, Vch, Vch, Vch, Dbl, Vch, Vch, Dbl, Nix, Nix, Dbl, Vch, Dbl, Vch, Vch, TBl, MBl, LBl, Blo, Vch, Str, Vch], // Double
        [Num, Tin, Sho, Lng, Flt, Dbl, Nul, Tsp, Big, Big, Dat, Tim, Dtm, Yea, Dat, Vch, Bit, Vec, Nix, Boo, Jso, Num, Enu, Set, TBl, MBl, LBl, Blo, Vch, Str, Geo], // Null
        [Vch, Vch, Vch, Vch, Vch, Vch, Tsp, Tsp, Vch, Vch, Dtm, Dtm, Dtm, Vch, Dtm, Vch, Vch, Nix, Nix, Vch, Vch, Vch, Vch, Vch, TBl, MBl, LBl, Blo, Vch, Str, Vch], // Timestamp
        [Num, Big, Big, Big, Dbl, Dbl, Big, Vch, Big, Big, Vch, Vch, Vch, Big, Dat, Vch, Big, Nix, Nix, Big, Vch, Num, Vch, Vch, TBl, MBl, LBl, Blo, Vch, Str, Vch], // Longlong
        [Num, I24, I24, Lng, Flt, Dbl, I24, Vch, Big, I24, Vch, Vch, Vch, I24, Dat, Vch, Big, Nix, Nix, I24, Vch, Num, Vch, Vch, TBl, MBl, LBl, Blo, Vch, Str, Vch], // Int24
        [Vch, Vch, Vch, Vch, Vch, Vch, Dat, Dtm, Vch, Vch, Dat, Dtm, Dtm, Vch, Dat, Vch, Vch, Nix, Nix, Vch, Vch, Vch, Vch, Vch, TBl, MBl, LBl, Blo, Vch, Str, Vch], // Date
        [Vch, Vch, Vch, Vch, Vch, Vch, Tim, Dtm, Vch, Vch, Dtm, Tim, Dtm, Vch, Dat, Vch, Vch, Nix, Nix, Vch, Vch, Vch, Vch, Vch, TBl, MBl, LBl, Blo, Vch, Str, Vch], // Time
        [Vch, Vch, Vch, Vch, Vch, Vch, Dtm, Dtm, Vch, Vch, Dtm, Dtm, Dtm, Vch, Dtm, Vch, Vch, Nix, Nix, Vch, Vch, Vch, Vch, Vch, TBl, MBl, LBl, Blo, Vch, Str, Vch], // Datetime
        [Dec, Sho, Sho, Lng, Flt, Dbl, Yea, Vch, Big, I24, Vch, Vch, Vch, Yea, Vch, Vch, Big, Nix, Nix, Sho, Vch, Num, Vch, Vch, TBl, MBl, LBl, Blo, Vch, Str, Vch], // Year
        [Vch, Vch, Vch, Vch, Vch, Vch, Dat, Dtm, Vch, Vch, Dat, Dtm, Dtm, Vch, Dat, Vch, Vch, Nix, Nix, Vch, Vch, Vch, Vch, Vch, TBl, MBl, LBl, Blo, Vch, Str, Vch], // Newdate
        [Vch, Vch, Vch, Vch, Vch, Vch, Vch, Vch, Vch, Vch, Vch, Vch, Vch, Vch, Vch, Vch, Vch, Nix, Nix, Vch, Vch, Vch, Vch, Vch, TBl, MBl, LBl, Blo, Vch, Vch, Vch], // Varchar
        [Num, Big, Big, Big, Dbl, Dbl, Bit, Vch, Big, Big, Vch, Vch, Vch, Big, Vch, Vch, Bit, Nix, Nix, Big, Vch, Num, Vch, Vch, TBl, MBl, LBl, Blo, Vch, Str, Vch], // Bit
        [Nix, Nix, Nix, Nix, Nix, Nix, Vec, Nix, Nix, Nix, Nix, Nix, Nix, Nix, Nix, Nix, Nix, Vec, Nix, Nix, Nix, Nix, Nix, Nix, Nix, Nix, Nix, Nix, Nix, Nix, Nix], // Vector
        [Nix, Nix, Nix, Nix, Nix, Nix, Nix, Nix, Nix, Nix, Nix, Nix, Nix, Nix, Nix, Nix, Nix, Nix, Nix, Nix, Nix, Nix, Nix, Nix, Nix, Nix, Nix, Nix, Nix, Nix, Nix], // Invalid
        [Num, Tin, Sho, Lng, Flt, Dbl, Boo, Vch, Big, I24, Vch, Vch, Vch, Sho, Vch, Vch, Big, Nix, Nix, Boo, Vch, Num, Vch, Vch, TBl, MBl, LBl, Blo, Vch, Str, Vch], // Bool
        [Vch, Vch, Vch, Vch, Vch, Vch, Jso, Vch, Vch, Vch, Vch, Vch, Vch, Vch, Vch, Vch, Vch, Nix, Nix, Vch, Jso, Vch, Vch, Vch, LBl, LBl, LBl, LBl, Vch, Str, Vch], // Json
        [Num, Num, Num, Num, Dbl, Dbl, Num, Vch, Num, Num, Vch, Vch, Vch, Num, Vch, Vch, Num, Nix, Nix, Num, Vch, Num, Vch, Vch, TBl, MBl, LBl, Blo, Vch, Str, Vch], // Newdecimal
        [Vch, Vch, Vch, Vch, Vch, Vch, Enu, Vch, Vch, Vch, Vch, Vch, Vch, Vch, Vch, Vch, Vch, Nix, Nix, Vch, Vch, Vch, Vch, Vch, TBl, MBl, LBl, Blo, Vch, Str, Vch], // Enum
        [Vch, Vch, Vch, Vch, Vch, Vch, Set, Vch, Vch, Vch, Vch, Vch, Vch, Vch, Vch, Vch, Vch, Nix, Nix, Vch, Vch, Vch, Vch, Vch, TBl, MBl, LBl, Blo, Vch, Str, Vch], // Set
        [TBl, TBl, TBl, TBl, TBl, TBl, TBl, TBl, TBl, TBl, TBl, TBl, TBl, TBl, TBl, TBl, TBl, Nix, Nix, TBl, LBl, TBl, TBl, TBl, TBl, MBl, LBl, Blo, TBl, TBl, TBl], // TinyBlob
        [MBl, MBl, MBl, MBl, MBl, MBl, MBl, MBl, MBl, MBl, MBl, MBl, MBl, MBl, MBl, MBl, MBl, Nix, Nix, MBl, LBl, MBl, MBl, MBl, MBl, MBl, LBl, MBl, MBl, MBl, MBl], // MediumBlob
        [LBl, LBl, LBl, LBl, LBl, LBl, LBl, LBl, LBl, LBl, LBl, LBl, LBl, LBl, LBl, LBl, LBl, Nix, Nix, LBl, LBl, LBl, LBl, LBl, LBl, LBl, LBl, LBl, LBl, LBl, LBl], // LongBlob
        [Blo, Blo, Blo, Blo, Blo, Blo, Blo, Blo, Blo, Blo, Blo, Blo, Blo, Blo, Blo, Blo, Blo, Nix, Nix, Blo, LBl, Blo, Blo, Blo, Blo, MBl, LBl, Blo, Blo, Blo, Blo], // Blob
        [Vch, Vch, Vch, Vch, Vch, Vch, Vch, Vch, Vch, Vch, Vch, Vch, Vch, Vch, Vch, Vch, Vch, Nix, Nix, Vch, Vch, Vch, Vch, Vch, TBl, MBl, LBl, Blo, Vch, Vch, Vch], // VarString
        [Str, Str, Str, Str, Str, Str, Str, Str, Str, Str, Str, Str, Str, Str, Str, Vch, Str, Nix, Nix, Str, Str, Str, Str, Str, TBl, MBl, LBl, Blo, Vch, Str, Str], // String
        [Vch, Vch, Vch, Vch, Vch, Vch, Geo, Vch, Vch, Vch, Vch, Vch, Vch, Vch, Vch, Vch, Vch, Nix, Nix, Vch, Vch, Vch, Vch, Vch, TBl, MBl, LBl, Blo, Vch, Str, Geo], // Geometry
    ]
};

/// `Field::field_type_merge`
pub fn field_type_merge(a: FieldType, b: FieldType) -> FieldType {
    FIELD_TYPES_MERGE_RULES[field_type2index(a)][field_type2index(b)]
}

/// `Field::result_merge_type`: the type in which values of a column are handled.
pub fn result_merge_type(t: FieldType) -> ItemResult {
    use FieldType::*;
    match t {
        Decimal | Newdecimal => ItemResult::Decimal,
        Tiny | Short | Long | Longlong | Int24 | Year | Bit | Bool => ItemResult::Int,
        Float | Double => ItemResult::Real,
        _ => ItemResult::String,
    }
}
