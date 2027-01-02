// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/create_field.h, sql/create_field.cc, sql/field.cc (make_field, calc_pack_length).

//! What makes a field: the column of a statement (`CreateField`), or the plain numbers of the dictionary (`FieldDefinition`).

use crate::*;
use mysys::my_decimal::*;
use mysys::my_time::{DATETIME_MAX_DECIMALS, fraction_bytes};
use mysys::{DateVal, DatetimeVal, MyDecimal, TimeVal};
use session::{Reported, Severity, Thd};
use std::sync::Arc;
use strings::{CharsetInfo, SqlString, my_charset_bin, my_charset_utf8mb4_0900_ai_ci};

/// `get_enum_pack_length`
pub fn get_enum_pack_length(elements: usize) -> u8 {
    if elements < 256 { 1 } else { 2 }
}

/// `get_set_pack_length`
pub fn get_set_pack_length(elements: usize) -> u8 {
    match elements.div_ceil(8) {
        n @ 0..=4 => n as u8,
        _ => 8,
    }
}

pub fn get_blob_type_from_length(length: usize) -> FieldType {
    match length {
        0..=0xff => FieldType::TinyBlob,
        0x100..=0xffff => FieldType::Blob,
        0x1_0000..=0xff_ffff => FieldType::MediumBlob,
        _ => FieldType::LongBlob,
    }
}

/// The digits of a fraction, from the display width of a type with `width` characters without it.
fn decimals_of(length: u32, width: u32) -> u32 {
    if length > width { length - 1 - width } else { 0 }
}

/// `calc_pack_length`: the bytes of a value. ENUM, SET and DECIMAL are not known by their length alone.
pub fn calc_pack_length(field_type: FieldType, length: u32) -> u32 {
    use FieldType::*;
    let fraction = |width| fraction_bytes(decimals_of(length, width).min(DATETIME_MAX_DECIMALS)) as u32;
    let blob = |packlength| packlength + BLOB_REF_LENGTH as u32;
    match field_type {
        VarString | String | Decimal => length,
        Varchar => length + if length < 256 { 1 } else { 2 },
        Bool | Year | Tiny => 1,
        Short => 2,
        Int24 | Newdate | Time => 3,
        Time2 => 3 + fraction(MAX_TIME_WIDTH),
        Timestamp => 4,
        Timestamp2 => 4 + fraction(MAX_DATETIME_WIDTH),
        Date | Long | Float => 4,
        Double | Datetime | Longlong => 8,
        Datetime2 => 5 + fraction(MAX_DATETIME_WIDTH),
        Null => 0,
        TinyBlob => blob(1),
        Blob => blob(2),
        MediumBlob => blob(3),
        Vector | LongBlob | Geometry | Json => blob(4),
        Bit => length / 8,
        Set | Enum | Newdecimal | Invalid | TypedArray => unreachable!("{field_type:?} has no length of its own"),
    }
}

/// The precision of a DECIMAL and the bytes of its value.
fn decimal_precision(length: u32, decimals: u32, is_unsigned: bool) -> (u32, u32) {
    let precision = my_decimal_length_to_precision(length, decimals, is_unsigned).min(DECIMAL_MAX_PRECISION as u32);
    (precision, my_decimal_get_binary_size(precision, decimals) as u32)
}

/// `calc_key_length`: the length of the whole value as a key part, without length bytes.
pub fn calc_key_length(field_type: FieldType, length: u32, decimals: u32, is_unsigned: bool, elements: usize) -> u32 {
    match field_type {
        FieldType::Geometry | FieldType::Json => 0,
        t if t.is_blob() => 0,
        FieldType::Varchar => length,
        FieldType::Enum => get_enum_pack_length(elements).into(),
        FieldType::Set => get_set_pack_length(elements).into(),
        FieldType::Bit => length.div_ceil(8),
        FieldType::Newdecimal => decimal_precision(length, decimals, is_unsigned).1,
        t => calc_pack_length(t, length),
    }
}

/// `calc_pack_length` of the dictionary's description.
pub fn calc_pack_length_dd(
    field_type: FieldType,
    char_length: u32,
    elements: usize,
    treat_bit_as_char: bool,
    numeric_scale: u32,
    is_unsigned: bool,
) -> u32 {
    match field_type {
        FieldType::Enum => get_enum_pack_length(elements).into(),
        FieldType::Set => get_set_pack_length(elements).into(),
        FieldType::Bit if treat_bit_as_char => char_length.div_ceil(8),
        FieldType::Newdecimal => decimal_precision(char_length, numeric_scale, is_unsigned).1,
        t => calc_pack_length(t, char_length),
    }
}

/// What `make_field` must know of the type.
#[derive(Clone, Debug)]
pub struct FieldDefinition<'a> {
    pub field_type: FieldType,
    /// Display width, or the longest value in bytes.
    pub field_length: u32,
    pub charset: &'static CharsetInfo,
    pub geom_type: GeometryType,
    pub auto_flags: u8,
    pub interval: Option<Arc<Typelib>>,
    pub field_name: &'a str,
    pub is_nullable: bool,
    pub is_zerofill: bool,
    pub is_unsigned: bool,
    pub decimals: u32,
    /// All bits of a BIT stand at its offset (`HA_CAN_BIT_FIELD` is not set).
    pub treat_bit_as_char: bool,
    /// Bytes of an ENUM or SET; 0: those that its number of values asks for.
    pub pack_length_override: u32,
    pub srid: Option<u32>,
    pub is_array: bool,
}

impl Default for FieldDefinition<'_> {
    fn default() -> Self {
        FieldDefinition {
            field_type: FieldType::Invalid,
            field_length: 0,
            charset: my_charset_bin,
            geom_type: GeometryType::Geometry,
            auto_flags: 0,
            interval: None,
            field_name: "",
            is_nullable: false,
            is_zerofill: false,
            is_unsigned: false,
            decimals: 0,
            treat_bit_as_char: false,
            pack_length_override: 0,
            srid: None,
            is_array: false,
        }
    }
}

/// Where a new field stands in its record.
#[derive(Clone, Copy, Debug, Default)]
pub struct FieldPlace {
    pub offset: u32,
    /// The byte and the bit (0 to 7) that the next null bit takes. The odd bits of a BIT follow it, or take its place.
    pub null_offset: u32,
    pub null_bit: u8,
    pub blob_index: u16,
}

/// `make_field`; `None` for a type of which there are no columns.
pub fn make_field(def: &FieldDefinition, place: FieldPlace) -> Option<Field> {
    let mut length = def.field_length;
    let mut charset = def.charset;
    let mut dec = 0;
    let mut flags = 0;
    let mut derivation = Derivation::Implicit;
    let zerofill = |flags: u32| flags | if def.is_zerofill { ZEROFILL_FLAG } else { 0 };
    let sign = if def.is_unsigned { UNSIGNED_FLAG } else { 0 };
    let num_flags = zerofill(sign);
    let blob_length = |packlength: u8| ((1u64 << (packlength * 8)) - 1) as u32;
    let interval = |f: fn(usize) -> u8| {
        let typelib = def.interval.clone().expect("the values of an ENUM or SET");
        let packlength = if def.pack_length_override != 0 {
            def.pack_length_override as u8
        } else {
            f(typelib.names.len())
        };
        (packlength, typelib)
    };
    let kind = match def.field_type {
        elt_type if def.is_array => {
            dec = match elt_type {
                FieldType::Time2 => decimals_of(length, MAX_TIME_WIDTH),
                FieldType::Datetime2 => decimals_of(length, MAX_DATETIME_WIDTH),
                _ => def.decimals,
            };
            flags = sign;
            if elt_type != FieldType::Varchar || charset == my_charset_bin {
                flags |= BINARY_FLAG;
            }
            FieldKind::TypedArray { elt_type }
        }
        FieldType::VarString | FieldType::String => FieldKind::String,
        FieldType::Varchar => FieldKind::Varstring {
            length_bytes: if length < 256 { 1 } else { 2 },
        },
        FieldType::Vector => FieldKind::Vector,
        FieldType::Blob | FieldType::TinyBlob | FieldType::MediumBlob | FieldType::LongBlob => {
            let packlength = (calc_pack_length(def.field_type, 0) - BLOB_REF_LENGTH as u32) as u8;
            length = blob_length(packlength);
            FieldKind::Blob { packlength }
        }
        FieldType::Geometry => {
            (length, charset) = (blob_length(4), my_charset_bin);
            FieldKind::Geometry {
                geometry_type: def.geom_type,
                srid: def.srid,
            }
        }
        FieldType::Json => {
            (length, charset) = (blob_length(4), strings::my_charset_utf8mb4_bin);
            FieldKind::Json
        }
        FieldType::Enum => {
            let (packlength, typelib) = interval(get_enum_pack_length);
            flags = ENUM_FLAG;
            FieldKind::Enum { packlength, typelib }
        }
        FieldType::Set => {
            let (packlength, typelib) = interval(get_set_pack_length);
            flags = SET_FLAG;
            FieldKind::Set { packlength, typelib }
        }
        FieldType::Newdecimal => {
            (dec, flags) = (def.decimals, num_flags);
            let (precision, _) = decimal_precision(length, dec, def.is_unsigned);
            FieldKind::NewDecimal {
                precision: precision as u8,
                keep_precision: false,
            }
        }
        FieldType::Float | FieldType::Double => {
            (dec, flags) = (def.decimals, num_flags);
            let not_fixed = dec >= DECIMAL_NOT_SPECIFIED as u32;
            if def.field_type == FieldType::Float {
                FieldKind::Float { not_fixed }
            } else {
                FieldKind::Double { not_fixed }
            }
        }
        FieldType::Tiny => FieldKind::Tiny,
        FieldType::Short => FieldKind::Short,
        FieldType::Int24 => FieldKind::Medium,
        FieldType::Long => FieldKind::Long,
        FieldType::Longlong => FieldKind::Longlong,
        FieldType::Year => {
            (length, flags) = (4, ZEROFILL_FLAG | UNSIGNED_FLAG);
            FieldKind::Year
        }
        FieldType::Timestamp | FieldType::Timestamp2 => {
            dec = decimals_of(length, MAX_DATETIME_WIDTH);
            if def.auto_flags != 0 && def.auto_flags & GENERATED_FROM_EXPRESSION == 0 {
                flags = TIMESTAMP_FLAG;
                if def.auto_flags & ON_UPDATE_NOW != 0 {
                    flags |= ON_UPDATE_NOW_FLAG;
                }
            }
            FieldKind::Timestamp
        }
        FieldType::Datetime | FieldType::Datetime2 => {
            dec = decimals_of(length, MAX_DATETIME_WIDTH);
            FieldKind::Datetime
        }
        FieldType::Time | FieldType::Time2 => {
            dec = decimals_of(length, MAX_TIME_WIDTH);
            FieldKind::Time
        }
        FieldType::Newdate => FieldKind::Date,
        FieldType::Null => FieldKind::Null,
        FieldType::Bit => {
            (flags, charset) = (UNSIGNED_FLAG, my_charset_bin);
            if def.treat_bit_as_char {
                FieldKind::BitAsChar
            } else {
                let bit = place.null_bit + def.is_nullable as u8;
                FieldKind::Bit {
                    bit_len: (length & 7) as u8,
                    bit_ofs: bit & 7,
                    bit_offset: place.null_offset + (bit >> 3) as u32,
                }
            }
        }
        FieldType::Decimal | FieldType::Date | FieldType::TypedArray | FieldType::Invalid | FieldType::Bool => {
            return None;
        }
    };
    let width = match kind {
        FieldKind::Date => Some(MAX_DATE_WIDTH),
        FieldKind::Time => Some(MAX_TIME_WIDTH),
        FieldKind::Datetime | FieldKind::Timestamp => Some(MAX_DATETIME_WIDTH),
        _ => None,
    };
    if let Some(width) = width {
        dec = dec.min(DATETIME_MAX_DECIMALS);
        length = width + if dec > 0 { dec + 1 } else { 0 };
        flags |= BINARY_FLAG;
    }
    if matches!(
        kind,
        FieldKind::Tiny | FieldKind::Short | FieldKind::Medium | FieldKind::Long | FieldKind::Longlong
    ) {
        flags = num_flags;
    }
    let (null_offset, null_bit) = match kind {
        FieldKind::Null => (0, 0),
        _ if def.is_nullable => (place.null_offset, 1 << place.null_bit),
        _ => (0, 0),
    };
    if null_bit == 0 && !matches!(kind, FieldKind::Null) {
        flags |= NOT_NULL_FLAG;
    }
    let mut field = Field {
        kind,
        field_name: def.field_name.to_owned(),
        field_index: 0,
        offset: place.offset,
        null_offset,
        null_bit,
        blob_index: place.blob_index,
        field_length: length,
        charset,
        derivation,
        dec: dec as u8,
        flags,
        db_name: "".into(),
        table_name: "".into(),
        comment: Vec::new(),
        auto_flags: def.auto_flags,
        hidden: HiddenType::Visible,
        conversion_is_strict: false,
        gcol_info: None,
        default_val_expr: None,
        masking_policy: None,
        key_start: 0,
        part_of_key: 0,
        part_of_sortkey: 0,
        part_of_prefixkey: 0,
        part_of_key_not_extended: 0,
        engine_attribute: Vec::new(),
        secondary_engine_attribute: Vec::new(),
    };
    if field.is_num() || field.is_temporal() {
        field.charset = my_charset_numeric;
        derivation = Derivation::Numeric;
    } else if field.is_str() {
        if !field.is_array() {
            field.dec = DECIMAL_NOT_SPECIFIED;
            // The value of JSON is handled as bytes; only its text is utf8mb4.
            if field.charset.is_binsort() {
                field.flags |= BINARY_FLAG;
            }
        }
        if field.is_blob() && !field.is_array() {
            field.flags |= BLOB_FLAG;
        }
    }
    field.derivation = derivation;
    Some(field)
}

/// A value that stands after DEFAULT: `Create_field::constant_default`, which in MySQL is a literal's `Item`.
#[derive(Clone, Debug)]
pub enum ConstantValue {
    Null,
    Int {
        value: i64,
        unsigned: bool,
    },
    Real(f64),
    Decimal(MyDecimal),
    /// Also a hexadecimal or bit literal, which is of `binary`.
    Str(SqlString),
    Time(TimeVal, u8),
    Date(DateVal),
    Datetime(DatetimeVal, u8),
}

/// `Create_field`: a column of CREATE or ALTER TABLE.
#[derive(Clone, Debug)]
pub struct CreateField {
    pub hidden: HiddenType,
    pub field_name: String,
    /// The column it was before (CHANGE).
    pub change: Option<String>,
    pub after: Option<String>,
    pub comment: Vec<u8>,
    pub constant_default: Option<ConstantValue>,
    /// A `real_type`.
    pub sql_type: FieldType,
    pub decimals: u32,
    pub flags: u32,
    pub auto_flags: u8,
    /// The values of an ENUM or SET in the character set of the column; before, `interval_list` has them as they were written.
    pub interval: Option<Arc<Typelib>>,
    pub interval_list: Vec<SqlString>,
    /// `binary` until the table's is known, unless `is_explicit_collation` is set or the type implies it.
    pub charset: &'static CharsetInfo,
    /// The statement names a character set or a collation for the column.
    pub is_explicit_collation: bool,
    /// `charset` counts all the same: that of a column that a query gives.
    pub has_charset: bool,
    pub geom_type: GeometryType,
    /// `field`: the number of the column in the table before ALTER TABLE.
    pub field: Option<u16>,
    /// How many characters that one holds
    pub old_char_length: u32,
    pub offset: u32,
    pub is_nullable: bool,
    pub is_zerofill: bool,
    pub is_unsigned: bool,
    pub treat_bit_as_char: bool,
    pub pack_length_override: u32,
    pub gcol_info: Option<Box<ValueGenerator>>,
    pub default_val_expr: Option<Box<ValueGenerator>>,
    pub masking_policy: Option<Box<str>>,
    pub srid: Option<u32>,
    pub is_array: bool,
    pub engine_attribute: Vec<u8>,
    pub secondary_engine_attribute: Vec<u8>,
    max_display_width: usize,
    explicit_display_width: bool,
}

impl Default for CreateField {
    fn default() -> CreateField {
        CreateField {
            hidden: HiddenType::Visible,
            field_name: String::new(),
            change: None,
            after: None,
            comment: Vec::new(),
            constant_default: None,
            sql_type: FieldType::Invalid,
            decimals: 0,
            flags: 0,
            auto_flags: 0,
            interval: None,
            interval_list: Vec::new(),
            charset: my_charset_bin,
            is_explicit_collation: false,
            has_charset: false,
            geom_type: GeometryType::Geometry,
            field: None,
            old_char_length: 0,
            offset: 0,
            is_nullable: false,
            is_zerofill: false,
            is_unsigned: false,
            treat_bit_as_char: false,
            pack_length_override: 0,
            gcol_info: None,
            default_val_expr: None,
            masking_policy: None,
            srid: None,
            is_array: false,
            engine_attribute: Vec::new(),
            secondary_engine_attribute: Vec::new(),
            max_display_width: 0,
            explicit_display_width: false,
        }
    }
}

const MAX_BIT_FIELD_LENGTH: usize = 64;
const MAX_FIELD_BLOBLENGTH: u64 = u32::MAX as u64;
/// 8 bytes of a TIMESTAMP as a number.
const MAX_DATETIME_COMPRESSED_WIDTH: usize = 14;

impl CreateField {
    /// `create_typelib`: the values in the character set of the column, without spaces at their ends.
    pub fn create_typelib(&mut self) {
        if self.interval.is_some() {
            return;
        }
        let cs = self.charset;
        let name = |s: &SqlString| {
            let mut value = SqlString::new(cs);
            value.copy_converted(s.as_bytes(), s.charset(), cs);
            let value = value.as_bytes();
            value[..cs.lengthsp(value)].into()
        };
        self.interval = Some(Arc::new(Typelib {
            names: self.interval_list.iter().map(name).collect(),
        }));
        self.interval_list.clear();
    }

    /// `Create_field(old_field, orig_field)`: the column as it is, for ALTER TABLE and CREATE TABLE … SELECT. `orig` is the column
    /// that tells the default, with the row of defaults of its table.
    pub fn from_field(thd: &mut Thd, old: &Field, orig: Option<(&Field, &Record)>) -> Result<CreateField, Reported> {
        let mut new = CreateField {
            hidden: old.hidden,
            field_name: old.field_name.clone(),
            comment: old.comment.clone(),
            sql_type: old.real_type(),
            decimals: old.dec.into(),
            flags: old.flags,
            auto_flags: old.auto_flags,
            interval: old.typelib().cloned(),
            charset: old.charset,
            field: Some(old.field_index),
            old_char_length: old.char_length() / old.charset.mbmaxlen,
            is_nullable: old.is_nullable(),
            gcol_info: old.gcol_info.clone(),
            default_val_expr: old.default_val_expr.clone(),
            masking_policy: old.masking_policy.clone(),
            is_array: old.is_array(),
            engine_attribute: old.engine_attribute.clone(),
            secondary_engine_attribute: old.secondary_engine_attribute.clone(),
            max_display_width: old.char_length() as usize,
            ..CreateField::default()
        };
        match old.kind {
            FieldKind::Blob { packlength } => {
                new.sql_type = match packlength {
                    1 => FieldType::TinyBlob,
                    2 => FieldType::Blob,
                    3 => FieldType::MediumBlob,
                    _ => FieldType::LongBlob,
                }
            }
            FieldKind::Geometry { geometry_type, srid } => (new.geom_type, new.srid) = (geometry_type, srid),
            FieldKind::Year => new.max_display_width = 4,
            FieldKind::Longlong => new.is_unsigned = old.is_unsigned(),
            _ => {}
        }
        if new.flags & (NO_DEFAULT_VALUE_FLAG | BLOB_FLAG) == 0
            && let Some((orig, default_values)) = orig
        {
            if new.sql_type.is_temporal_with_date_and_time() {
                new.auto_flags = orig.auto_flags & (DEFAULT_NOW | ON_UPDATE_NOW | GENERATED_FROM_EXPRESSION);
            }
            if orig.has_insert_default_constant_expression() && !orig.is_null(default_values) {
                let mut buf = SqlString::new(orig.charset);
                let value = orig.val_str(thd, default_values, &mut buf)?;
                new.constant_default = Some(ConstantValue::Str(SqlString::from_bytes(value, new.charset)));
            }
        }
        Ok(new)
    }

    /// `init`: from what the parser read. The length is in characters, `modifier` has flags of the column. `default_now`: DEFAULT is
    /// the function NOW, `default_value` is the constant after it.
    pub fn init(
        thd: &mut Thd,
        field_name: &str,
        field_type: FieldType,
        length: Option<&[u8]>,
        decimals: Option<&[u8]>,
        mut modifier: u32,
        default_value: Option<ConstantValue>,
        default_now: bool,
        on_update_now: bool,
        comment: &[u8],
        change: Option<&str>,
        interval_list: Vec<SqlString>,
        charset: Option<&'static CharsetInfo>,
        has_explicit_collation: bool,
        geom_type: GeometryType,
        gcol_info: Option<Box<ValueGenerator>>,
        default_val_expr: Option<Box<ValueGenerator>>,
        masking_policy: Option<Box<str>>,
        srid: Option<u32>,
        hidden: HiddenType,
        is_array: bool,
    ) -> Result<CreateField, Reported> {
        let mut new = CreateField {
            hidden,
            field_name: field_name.to_owned(),
            change: change.map(str::to_owned),
            comment: comment.to_vec(),
            sql_type: field_type,
            decimals: decimals.map_or(0, atoi),
            flags: modifier,
            is_explicit_collation: charset.is_some(),
            geom_type,
            is_nullable: modifier & NOT_NULL_FLAG == 0,
            masking_policy,
            srid,
            is_array,
            ..CreateField::default()
        };
        if let Some(cs) = charset {
            new.charset = if !has_explicit_collation && cs == my_charset_utf8mb4_0900_ai_ci {
                let id = thd.variables.default_collation_for_utf8mb4;
                id.get().unwrap_or(cs)
            } else {
                cs
            };
        }
        let no_default = default_value.is_none() && !default_now && default_val_expr.is_none();
        for (on, flag) in [
            (default_now, DEFAULT_NOW),
            (on_update_now, ON_UPDATE_NOW),
            (modifier & AUTO_INCREMENT_FLAG != 0, NEXT_NUMBER),
            (default_val_expr.is_some(), GENERATED_FROM_EXPRESSION),
        ] {
            if on {
                new.auto_flags |= flag;
            }
        }
        let name = || errors::Arg::from(field_name);
        if field_type.is_temporal() {
            new.flags |= BINARY_FLAG;
            new.charset = my_charset_numeric;
            if new.decimals > DATETIME_MAX_DECIMALS {
                let args = [new.decimals.into(), name(), DATETIME_MAX_DECIMALS.into()];
                return Err(thd.my_error(errors::ER_TOO_BIG_PRECISION, &args));
            }
        } else if new.decimals >= DECIMAL_NOT_SPECIFIED as u32 {
            let args = [new.decimals.into(), name(), (DECIMAL_NOT_SPECIFIED as u32 - 1).into()];
            return Err(thd.my_error(errors::ER_TOO_BIG_SCALE, &args));
        }
        (new.gcol_info, new.default_val_expr) = (gcol_info, default_val_expr);
        let has_default = default_value.is_some() || default_now;
        if new.default_val_expr.is_none() {
            new.constant_default = default_value;
        }
        if no_default
            && modifier & NOT_NULL_FLAG != 0
            && modifier & AUTO_INCREMENT_FLAG == 0
            && (thd.variables.explicit_defaults_for_timestamp || !field_type.is_timestamp())
        {
            new.flags |= NO_DEFAULT_VALUE_FLAG;
        }
        let mut length = length;
        if let Some(text) = length {
            let digits = text.iter().take_while(|c| c.is_ascii_digit());
            let n = digits.fold(0u64, |n, c| n.saturating_mul(10).saturating_add((c - b'0') as u64));
            if n > MAX_FIELD_BLOBLENGTH {
                return Err(thd.my_error(errors::ER_TOO_BIG_DISPLAYWIDTH, &[name(), MAX_FIELD_BLOBLENGTH.into()]));
            }
            new.max_display_width = n as usize;
            new.explicit_display_width = true;
            if n == 0 {
                length = None;
            }
        }
        let sign_len = (modifier & UNSIGNED_FLAG == 0) as usize;
        let mut allowed_modifier = 0;
        let mut max_field_charlength = MAX_FIELD_CHARLENGTH as usize;
        let bigger = |thd: &mut Thd| Err(thd.my_error(errors::ER_M_BIGGER_THAN_D, &[name()]));
        match field_type {
            FieldType::Tiny | FieldType::Short | FieldType::Int24 | FieldType::Long | FieldType::Longlong => {
                if length.is_none() {
                    new.max_display_width = match field_type {
                        FieldType::Tiny => 3 + sign_len,
                        FieldType::Short => 5 + sign_len,
                        FieldType::Int24 => 8 + sign_len,
                        FieldType::Long => 10 + sign_len,
                        _ => 20,
                    };
                }
                allowed_modifier = AUTO_INCREMENT_FLAG;
            }
            FieldType::Null | FieldType::Invalid | FieldType::Bool | FieldType::String => {}
            FieldType::Newdecimal => {
                let mut precision = new.max_display_width as u32;
                my_decimal_trim(&mut precision, &mut new.decimals);
                if precision > DECIMAL_MAX_PRECISION as u32 {
                    let args = [precision.into(), name(), (DECIMAL_MAX_PRECISION as u32).into()];
                    return Err(thd.my_error(errors::ER_TOO_BIG_PRECISION, &args));
                }
                if precision < new.decimals {
                    return bigger(thd);
                }
                let unsigned = modifier & UNSIGNED_FLAG != 0;
                new.max_display_width =
                    my_decimal_precision_to_length(precision, new.decimals as u8, unsigned) as usize;
            }
            FieldType::Varchar => max_field_charlength = MAX_FIELD_VARCHARLENGTH as usize,
            FieldType::Vector | FieldType::Blob | FieldType::TinyBlob | FieldType::LongBlob | FieldType::MediumBlob => {
                let max_bytes = VECTOR_PRECISION * VECTOR_MAX_DIMENSIONS;
                if field_type == FieldType::Vector && new.max_display_width > max_bytes as usize {
                    // MySQL goes on, so that the check of the width below reports it again.
                    let width = new.max_display_width;
                    let dimensions = width / VECTOR_PRECISION as usize;
                    let max = VECTOR_MAX_DIMENSIONS.into();
                    let args = [width.into(), dimensions.into(), max_bytes.into(), max, name()];
                    let _ = thd.my_error(errors::ER_EXCEEDS_VECTOR_MAX_DIMENSIONS, &args);
                } else {
                    if has_default {
                        let empty = matches!(&new.constant_default, Some(ConstantValue::Str(s)) if s.is_empty());
                        if !empty || thd.is_strict_mode() {
                            return Err(thd.my_error(errors::ER_BLOB_CANT_HAVE_DEFAULT, &[name()]));
                        }
                        thd.push_warning(Severity::Warning, errors::ER_BLOB_CANT_HAVE_DEFAULT, &[name()]);
                        new.constant_default = None;
                        new.flags |= NO_DEFAULT_VALUE_FLAG;
                    }
                    new.flags |= BLOB_FLAG;
                }
            }
            FieldType::Json | FieldType::Geometry => {
                if has_default {
                    return Err(thd.my_error(errors::ER_BLOB_CANT_HAVE_DEFAULT, &[name()]));
                }
                new.flags |= BLOB_FLAG;
            }
            FieldType::Year => {
                new.max_display_width = 4;
                new.flags |= ZEROFILL_FLAG | UNSIGNED_FLAG;
            }
            FieldType::Float if length.is_some() && decimals.is_none() => {
                match new.max_display_width {
                    54.. => return Err(thd.my_error(errors::ER_WRONG_FIELD_SPEC, &[name()])),
                    25.. => {
                        new.sql_type = FieldType::Double;
                        new.max_display_width = MAX_DOUBLE_STR_LENGTH as usize;
                    }
                    _ => new.max_display_width = MAX_FLOAT_STR_LENGTH as usize,
                }
                new.decimals = DECIMAL_NOT_SPECIFIED.into();
            }
            FieldType::Float | FieldType::Double => {
                if length.is_none() && decimals.is_none() {
                    new.max_display_width = if field_type == FieldType::Float {
                        MAX_FLOAT_STR_LENGTH as usize
                    } else {
                        MAX_DOUBLE_STR_LENGTH as usize
                    };
                    new.decimals = DECIMAL_NOT_SPECIFIED.into();
                } else if new.max_display_width < new.decimals as usize {
                    return bigger(thd);
                }
            }
            FieldType::Timestamp | FieldType::Timestamp2 => {
                if field_type == FieldType::Timestamp {
                    new.flags |= ZEROFILL_FLAG | UNSIGNED_FLAG;
                }
                if length.is_none() {
                    new.max_display_width = with_fraction(MAX_DATETIME_WIDTH, new.decimals);
                } else if new.max_display_width != MAX_DATETIME_WIDTH as usize {
                    new.max_display_width = new
                        .max_display_width
                        .next_multiple_of(2)
                        .min(MAX_DATETIME_COMPRESSED_WIDTH);
                }
                max_field_charlength = u32::MAX as usize;
            }
            FieldType::Date | FieldType::Newdate => {
                new.sql_type = FieldType::Newdate;
                new.max_display_width = MAX_DATE_WIDTH as usize;
            }
            FieldType::Time | FieldType::Time2 => new.max_display_width = with_fraction(MAX_TIME_WIDTH, new.decimals),
            FieldType::Datetime | FieldType::Datetime2 => {
                new.max_display_width = with_fraction(MAX_DATETIME_WIDTH, new.decimals);
            }
            FieldType::Set | FieldType::Enum => new.interval_list = interval_list,
            FieldType::Bit => {
                if length.is_none() {
                    return Err(thd.my_error(errors::ER_INVALID_FIELD_SIZE, &[name()]));
                }
                if new.max_display_width > MAX_BIT_FIELD_LENGTH {
                    let args = [name(), MAX_BIT_FIELD_LENGTH.into()];
                    return Err(thd.my_error(errors::ER_TOO_BIG_DISPLAYWIDTH, &args));
                }
            }
            FieldType::VarString | FieldType::Decimal | FieldType::TypedArray => {
                unreachable!("the parser has no such type")
            }
        }
        let is_string = matches!(field_type, FieldType::Varchar | FieldType::String);
        let too_long = new.max_display_width > max_field_charlength
            && !matches!(field_type, FieldType::Set | FieldType::Enum)
            && (field_type != FieldType::Varchar || has_default);
        let zero = new.max_display_width == 0 && new.explicit_display_width && !is_string;
        if new.flags & BLOB_FLAG == 0 && (too_long || zero) {
            let code = if is_string {
                errors::ER_TOO_BIG_FIELDLENGTH
            } else {
                errors::ER_TOO_BIG_DISPLAYWIDTH
            };
            return Err(thd.my_error(code, &[name(), max_field_charlength.into()]));
        }
        modifier &= AUTO_INCREMENT_FLAG;
        if modifier & !allowed_modifier != 0 {
            return Err(thd.my_error(errors::ER_WRONG_FIELD_SPEC, &[name()]));
        }
        Ok(new)
    }

    /// `init_for_tmp_table`
    pub fn init_for_tmp_table(
        sql_type: FieldType,
        length: u32,
        decimals: u32,
        is_nullable: bool,
        is_unsigned: bool,
        pack_length_override: u32,
        field_name: &str,
    ) -> CreateField {
        let has_decimals = matches!(
            sql_type,
            FieldType::Newdecimal | FieldType::Decimal | FieldType::Float | FieldType::Double
        );
        CreateField {
            field_name: field_name.to_owned(),
            sql_type: if sql_type == FieldType::Date {
                FieldType::Newdate
            } else {
                sql_type
            },
            max_display_width: length as usize,
            treat_bit_as_char: sql_type == FieldType::Bit,
            decimals: if has_decimals { decimals } else { 0 },
            is_nullable,
            is_unsigned,
            pack_length_override,
            ..CreateField::default()
        }
    }

    pub fn explicit_display_width(&self) -> bool {
        self.explicit_display_width
    }

    pub fn set_max_display_width_from_create_field(&mut self, other: &CreateField) {
        self.max_display_width = other.max_display_width_in_codepoints();
    }

    pub fn is_virtual_gcol(&self) -> bool {
        self.gcol_info.as_ref().is_some_and(|g| !g.stored)
    }

    pub fn is_field_for_functional_index(&self) -> bool {
        self.hidden == HiddenType::HiddenSql
    }

    pub fn is_hidden_by_system(&self) -> bool {
        matches!(self.hidden, HiddenType::HiddenSe | HiddenType::HiddenSql)
    }

    /// The longest value of a blob in bytes, if the type tells it.
    fn blob_width(&self) -> Option<usize> {
        match self.sql_type {
            FieldType::TinyBlob => Some(0xff),
            FieldType::Blob if !self.explicit_display_width => Some(0xffff),
            FieldType::MediumBlob => Some(0xff_ffff),
            FieldType::LongBlob | FieldType::Json | FieldType::Geometry => Some(u32::MAX as usize),
            _ => None,
        }
    }

    pub fn max_display_width_in_codepoints(&self) -> usize {
        if let (FieldType::Enum | FieldType::Set, Some(interval)) = (self.sql_type, &self.interval) {
            let lengths = interval.names.iter().map(|name| self.charset.numchars(name));
            let width = if self.sql_type == FieldType::Enum {
                lengths.max().unwrap_or(0)
            } else {
                lengths.sum::<usize>() + interval.names.len().saturating_sub(1)
            };
            return width.min(MAX_FIELD_WIDTH as usize - 1);
        }
        self.blob_width()
            .map_or(self.max_display_width, |width| width / self.charset.mbmaxlen as usize)
    }

    pub fn max_display_width_in_bytes(&self) -> usize {
        let t = self.sql_type;
        if t.is_numeric() || t.is_temporal() || t == FieldType::Bit {
            return self.max_display_width_in_codepoints();
        }
        self.blob_width().unwrap_or_else(|| {
            (self.max_display_width_in_codepoints() * self.charset.mbmaxlen as usize).min(u32::MAX as usize)
        })
    }

    pub fn pack_length(&self, dont_override: bool) -> usize {
        if !dont_override && self.pack_length_override != 0 {
            return self.pack_length_override as usize;
        }
        let elements = self
            .interval
            .as_ref()
            .map_or(self.interval_list.len(), |i| i.names.len());
        let width = self.max_display_width_in_bytes() as u32;
        let unsigned = self.flags & UNSIGNED_FLAG != 0;
        calc_pack_length_dd(
            self.sql_type,
            width,
            elements,
            self.treat_bit_as_char,
            self.decimals,
            unsigned,
        ) as usize
    }

    pub fn key_length(&self) -> usize {
        match self.sql_type {
            t if t.can_have_key_part() || t == FieldType::Json => self.max_display_width_in_bytes(),
            FieldType::Enum | FieldType::Set => self.pack_length(false),
            FieldType::Bit if self.treat_bit_as_char => self.pack_length(false),
            FieldType::Bit => self.pack_length(false) + (self.max_display_width_in_bytes() & 7 != 0) as usize,
            _ => self.pack_length(self.is_array),
        }
    }

    pub fn definition(&self) -> FieldDefinition<'_> {
        FieldDefinition {
            field_type: self.sql_type,
            field_length: self.max_display_width_in_bytes() as u32,
            charset: self.charset,
            geom_type: self.geom_type,
            auto_flags: self.auto_flags,
            interval: self.interval.clone(),
            field_name: &self.field_name,
            is_nullable: self.is_nullable,
            is_zerofill: self.is_zerofill,
            is_unsigned: self.is_unsigned,
            decimals: self.decimals,
            treat_bit_as_char: self.treat_bit_as_char,
            pack_length_override: self.pack_length_override,
            srid: self.srid,
            is_array: self.is_array,
        }
    }

    /// `make_field(create_field, …)`
    pub fn make_field(&self, place: FieldPlace) -> Option<Field> {
        make_field(&self.definition(), place)
    }
}

fn with_fraction(width: u32, decimals: u32) -> usize {
    (width + if decimals > 0 { 1 + decimals } else { 0 }) as usize
}

fn atoi(s: &[u8]) -> u32 {
    (s.iter().take_while(|c| c.is_ascii_digit()))
        .fold(0, |n: u32, c| n.saturating_mul(10).saturating_add((c - b'0') as u32))
}
