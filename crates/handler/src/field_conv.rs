// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/field_conv.cc, sql/item.cc (what the save_in_field_inner of items do with a field).

//! Values and columns stored in columns. MySQL writes into a field while it reads the item or the other field. Here reading comes first and gives
//! a [`ToStore`], since both may lie in the same row.

use crate::TypeConversionStatus as Status;
use crate::*;
use mysys::my_time::*;
use mysys::{DateVal, DatetimeVal, MyDecimal, TimeVal};
use session::sql_time::*;
use session::{CheckFields, Reported, Severity, Thd};
use std::cell::Cell;
use std::cmp::Ordering;
use strings::{CharsetInfo, SqlString, my_charset_bin};

/// `no_conversions` of `save_in_field`, and what `TABLE` says about the AUTO_INCREMENT column.
#[derive(Clone, Copy, Default)]
pub struct Saving<'a> {
    /// A NULL that does not fit is an error without a message, instead of the default value of the type.
    pub no_conversions: bool,
    /// The field is `TABLE::next_number_field`: this cell is `autoinc_field_has_explicit_non_null_value`, which a NULL turns off.
    pub next_number: Option<&'a Cell<bool>>,
}

/// What an item leaves in a field. Bytes and text stand in the buffer that was given beside it.
#[derive(Debug)]
pub enum ToStore {
    /// It lies there already.
    Same,
    /// NULL, by `set_field_to_null_with_conversions`.
    Null,
    /// NULL, by `set_field_to_null`.
    PlainNull,
    /// The bytes of a field that lies in its record as the other does.
    Image,
    /// The value of an ENUM that is none (0).
    EnumZero,
    Int(i64, bool),
    Real(f64),
    Decimal(MyDecimal),
    Str(&'static CharsetInfo),
    Time(TimeVal, u8),
    Date(DateVal),
    Datetime(DatetimeVal, u8),
    /// The moment the statement began.
    Now,
    /// `DEFAULT`
    Default,
    /// Bytes in hexadecimal, for a number.
    HexNumber,
    /// A JSON document in its binary form, for a JSON column.
    Json,
}

/// `set_field_to_null`
pub fn set_field_to_null(thd: &mut Thd, field: &Field, row: &mut Record) -> Status {
    if field.is_nullable() || field.is_tmp_nullable(row) {
        field.set_null(thd, row);
        let _ = field.reset(row);
        return Status::Ok;
    }
    let _ = field.reset(row);
    match thd.check_for_truncated_fields {
        CheckFields::Warn => {
            field.set_warning(thd, Severity::Warning, errors::WARN_DATA_TRUNCATED, 1);
            Status::Ok
        }
        CheckFields::Ignore => Status::Ok,
        CheckFields::ErrorForNull => bad_null(thd, field, errors::ER_BAD_NULL_ERROR),
    }
}

fn bad_null(thd: &mut Thd, field: &Field, code: u32) -> Status {
    let _ = thd.my_error(code, &[(&field.field_name).into()]);
    Status::ErrNullConstraintViolation
}

/// `set_field_to_null_with_conversions`
pub fn set_field_to_null_with_conversions(thd: &mut Thd, field: &Field, row: &mut Record, how: Saving) -> Status {
    if field.is_nullable() {
        field.set_null(thd, row);
        let _ = field.reset(row);
        return Status::Ok;
    }
    if how.no_conversions {
        return Status::ErrNullConstraintViolation;
    }
    if field.field_type() == FieldType::Timestamp && !thd.variables.explicit_defaults_for_timestamp {
        if field.is_gcol() {
            return bad_null(thd, field, errors::ER_BAD_NULL_ERROR);
        }
        field.store_now(thd, row);
        return Status::Ok;
    }
    let _ = field.reset(row);
    if let Some(explicit) = how.next_number {
        explicit.set(false);
        return Status::Ok;
    }
    if field.is_tmp_nullable(row) {
        field.set_null(thd, row);
        let _ = field.reset(row);
        return Status::Ok;
    }
    if field.field_type() == FieldType::Geometry {
        return bad_null(thd, field, errors::ER_BAD_NULL_ERROR_NOT_IGNORED);
    }
    if thd.check_for_truncated_fields == CheckFields::ErrorForNull {
        return bad_null(thd, field, errors::ER_BAD_NULL_ERROR);
    }
    if thd.check_for_truncated_fields == CheckFields::Warn {
        field.set_warning_once(thd, row, Severity::Warning, errors::ER_BAD_NULL_ERROR);
    }
    if field.field_type() == FieldType::Blob {
        return field.store_str(thd, row, b"", field.charset);
    }
    Status::Ok
}

/// `fields_are_memcpyable`: the bytes of one are the value of the other.
pub fn fields_are_memcpyable(thd: &Thd, to: &Field, from: &Field) -> bool {
    use FieldType::*;
    let real_type = to.real_type();
    if real_type != from.real_type() || to.is_array() || from.is_array() || to.is_blob() {
        return false;
    }
    if matches!(real_type, Varchar | Enum | Set | Bit)
        || to.charset != from.charset
        || to.pack_length() != from.pack_length()
        || to.is_unsigned() != from.is_unsigned()
    {
        return false;
    }
    if real_type == Newdecimal && (to.field_length != from.field_length || to.dec != from.dec) {
        return false;
    }
    let to_type = to.field_type();
    if to_type.is_temporal_with_time() && to.dec != from.dec {
        return false;
    }
    let modes = session::MODE_NO_ZERO_IN_DATE | session::MODE_NO_ZERO_DATE | session::MODE_INVALID_DATES;
    if thd.variables.sql_mode & modes != 0 {
        if matches!(to_type, Date | Datetime) {
            return false;
        }
        if thd.variables.explicit_defaults_for_timestamp && to_type == Timestamp {
            return false;
        }
    }
    true
}

/// `field_conv`, without storing: the value of a field that is not NULL, as another takes it.
pub fn read_field(
    thd: &mut Thd,
    to: &Field,
    from: &Field,
    row: &Record,
    buf: &mut SqlString,
) -> Result<ToStore, Reported> {
    use FieldType::*;
    let ok = Ok::<ToStore, Reported>;
    if fields_are_memcpyable(thd, to, from) {
        let at = from.offset as usize;
        buf.copy_from(&row.buf[at..at + from.pack_length() as usize], my_charset_bin);
        return ok(ToStore::Image);
    }
    let (from_type, to_type) = (from.field_type(), to.field_type());
    let (from_real, to_real) = (from.real_type(), to.real_type());
    if (to_real, from_real) == (Varchar, Varchar)
        && to.charset == from.charset
        && to.length_bytes() == from.length_bytes()
    {
        buf.copy_from(varstring_to_copy(thd, to, from, row), from.charset);
        return ok(ToStore::Str(from.charset));
    }
    let temporal = |t: FieldType| t.is_temporal() && t != Year;
    let number = matches!(
        to.result_type(),
        ItemResult::Int | ItemResult::Real | ItemResult::Decimal
    );
    if (from_type, to_type) == (Json, Json) {
        buf.copy_from(from.blob_data(row), my_charset_bin);
        return ok(ToStore::Json);
    }
    if to_type == Blob {
        from.val_str_into(thd, row, buf)?;
        return ok(ToStore::Str(from.charset));
    }
    if (from_real, to_real) == (Enum, Enum) && from.val_int(thd, row)? == 0 {
        return ok(ToStore::EnumZero);
    }
    if temporal(from_type) && to.result_type() == ItemResult::Int {
        return ok(match from_type {
            Time => {
                let time = from.val_time(thd, row)?.unwrap_or_default();
                let nr = if thd.is_fsp_truncate_mode() {
                    time.to_int_truncated()
                } else {
                    time.to_int_rounded()
                };
                ToStore::Int(nr, false)
            }
            Date => ToStore::Date(from.val_date(thd, row, 0)?.unwrap_or_default()),
            _ => {
                let dt = from.val_datetime(thd, row, 0)?.unwrap_or(MysqlTime::ZERO_DATETIME);
                let mut warnings = 0;
                let nr = if thd.is_fsp_truncate_mode() {
                    TIME_to_ulonglong_datetime(&dt)
                } else {
                    TIME_to_ulonglong_datetime_round(&dt, &mut warnings)
                };
                propagate_datetime_overflow(thd, &mut warnings);
                ToStore::Int(nr as i64, false)
            }
        });
    }
    if temporal(from_type) && number {
        return ok(ToStore::Decimal(from.val_decimal(thd, row)?));
    }
    if temporal(from_type) && temporal(to_type) {
        return read_temporal(thd, from, row);
    }
    if from_type == Json {
        let value = match to_type {
            _ if to_type.is_integer() || to_type == Year => ToStore::Int(from.val_int(thd, row)?, from.is_unsigned()),
            Newdecimal => ToStore::Decimal(from.val_decimal(thd, row)?),
            Float | Double => ToStore::Real(from.val_real(thd, row)?),
            // What is no date or time counts as zero.
            Time => ToStore::Time(from.val_time(thd, row)?.unwrap_or_default(), 6),
            Date | Newdate => ToStore::Date(from.val_date(thd, row, 0)?.unwrap_or_default()),
            Datetime | Timestamp => {
                let dt = from.val_datetime(thd, row, 0)?.unwrap_or(MysqlTime::ZERO_DATETIME);
                ToStore::Datetime(dt, 6)
            }
            _ => ToStore::Same,
        };
        if !matches!(value, ToStore::Same) {
            return ok(value);
        }
    }
    let numbered = matches!(from_real, Enum | Set);
    if from.result_type() == ItemResult::String && (to.result_type() == ItemResult::String || !numbered) {
        from.val_str_into(thd, row, buf)?;
        return ok(ToStore::Str(from.charset));
    }
    ok(match from.result_type() {
        ItemResult::Real => ToStore::Real(from.val_real(thd, row)?),
        ItemResult::Decimal => ToStore::Decimal(from.val_decimal(thd, row)?),
        _ => ToStore::Int(from.val_int(thd, row)?, from.flags & UNSIGNED_FLAG != 0),
    })
}

/// `copy_temporal`
fn read_temporal(thd: &mut Thd, from: &Field, row: &Record) -> Result<ToStore, Reported> {
    Ok(match from.field_type() {
        FieldType::Time => ToStore::Time(from.val_time(thd, row)?.unwrap_or_default(), from.dec),
        FieldType::Date => ToStore::Date(from.val_date(thd, row, 0)?.unwrap_or_default()),
        _ => {
            let dt = from.val_datetime(thd, row, 0)?.unwrap_or(MysqlTime::ZERO_DATETIME);
            ToStore::Datetime(dt, 0)
        }
    })
}

impl ToStore {
    /// Stores it: the second half of every `save_in_field_inner`.
    pub fn store(self, thd: &mut Thd, to: &Field, row: &mut Record, buf: &SqlString, how: Saving) -> Status {
        match self {
            ToStore::Same => return Status::Ok,
            ToStore::Null => return set_field_to_null_with_conversions(thd, to, row, how),
            ToStore::PlainNull => return set_field_to_null(thd, to, row),
            ToStore::Default => unreachable!("only a table has default values"),
            _ => to.set_notnull(row),
        }
        match self {
            ToStore::Int(nr, unsigned) => to.store_int(thd, row, nr, unsigned),
            ToStore::Real(nr) => to.store_real(thd, row, nr),
            ToStore::Decimal(value) => to.store_decimal(thd, row, &value),
            ToStore::Str(cs) => to.store_str(thd, row, buf.as_bytes(), cs),
            ToStore::Time(time, dec) => to.store_time(thd, row, time, dec),
            ToStore::Date(date) => to.store_date(thd, row, date),
            ToStore::Datetime(dt, dec) => to.store_datetime(thd, row, &dt, dec),
            ToStore::Now => {
                to.store_now(thd, row);
                Status::Ok
            }
            ToStore::Image => {
                let at = to.offset as usize;
                row.buf[at..at + buf.len()].copy_from_slice(buf.as_bytes());
                Status::Ok
            }
            ToStore::EnumZero => {
                to.store_type(row, 0);
                Status::Ok
            }
            ToStore::Json => to.store_json_binary(thd, row, buf.as_bytes()),
            ToStore::HexNumber => store_hex_number(thd, to, row, buf.as_bytes()),
            _ => unreachable!("done above"),
        }
    }
}

/// `Item_default_value::save_in_field_inner` of a bare `DEFAULT`. A default that is an expression is the caller's: it owns the items of the table.
pub fn store_default(thd: &mut Thd, to: &Field, row: &mut Record, default_values: &Record) -> Status {
    let has = |flag| to.flags & flag != 0;
    if has(NO_DEFAULT_VALUE_FLAG) && to.default_val_expr.is_none() && to.real_type() != FieldType::Enum {
        if to.reset(row) != Status::Ok {
            let _ = thd.my_error(errors::ER_CANT_CREATE_GEOMETRY_OBJECT, &[]);
            return Status::ErrBadValue;
        }
        let args = [(&to.field_name).into()];
        thd.push_warning(Severity::Warning, errors::ER_NO_DEFAULT_FOR_FIELD, &args);
        return Status::ErrBadValue;
    }
    to.set_default(thd, row, default_values);
    to.validate_stored_val(thd, row)
}

/// `Item_hex_string::save_in_field_inner` for a number.
fn store_hex_number(thd: &mut Thd, to: &Field, row: &mut Record, bytes: &[u8]) -> Status {
    let unsigned = to.flags & UNSIGNED_FLAG != 0;
    if bytes.is_empty() {
        let _ = to.reset(row);
        return Status::WarnOutOfRange;
    }
    let nr = bytes.iter().fold(0, |v, &b| v << 8 | b as u64);
    let fits = bytes.len() <= 8 && (unsigned || nr <= i64::MAX as u64);
    if fits {
        return to.store_int(thd, row, nr as i64, true);
    }
    let largest = if unsigned { u64::MAX } else { i64::MAX as u64 };
    let status = to.store_int(thd, row, largest as i64, true);
    if status == Status::Ok {
        to.set_warning(thd, Severity::Warning, errors::ER_WARN_DATA_OUT_OF_RANGE, 1);
        return Status::WarnOutOfRange;
    }
    status
}

/// `field_conv` of a field that may be NULL, as `Copy_field` and `Item_field::save_in_field_inner` do it, between two rows.
pub fn field_conv(
    thd: &mut Thd,
    to: &Field,
    to_row: &mut Record,
    from: &Field,
    from_row: &Record,
    how: Saving,
) -> Status {
    let mut buf = Buf::new();
    let value = if from.is_null(from_row) {
        Ok(ToStore::Null)
    } else {
        read_field(thd, to, from, from_row, &mut buf)
    };
    match value {
        Ok(value) => value.store(thd, to, to_row, &buf, how),
        Err(_) => Status::ErrBadValue,
    }
}

/// `m_do_copy`: what a NULL becomes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CopyNull {
    /// The target has no type (`do_skip`).
    Skip,
    /// `do_copy_null`
    Null,
    /// `do_copy_timestamp`
    Timestamp,
    /// `do_copy_next_number`
    NextNumber,
    /// `do_copy_not_null`
    NotNull,
    /// `do_copy_maybe_null`: there is none, but the target could be one from the row before.
    MaybeNull,
    /// There is none.
    Never,
}

/// `m_do_copy2`: how a value is copied.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CopyValue {
    Eq,
    Blob,
    ConvBlob,
    String,
    Enum,
    Int,
    Real,
    Decimal,
    Temporal,
    CutString,
    CutStringComplex,
    ExpandBinary,
    ExpandString,
    Varstring,
}

/// `Copy_field`: a column that is copied to another for many rows. How is found once; both fields are given again with each row.
#[derive(Clone, Copy, Debug)]
pub struct CopyField {
    null: CopyNull,
    value: CopyValue,
}

/// `is_subtype_of`
fn is_subtype_of(sub: GeometryType, of: GeometryType) -> bool {
    use GeometryType::*;
    of == Geometry || of == Geometrycollection && matches!(sub, Multipoint | Multilinestring | Multipolygon)
}

/// `set_to_is_null`
fn set_to_is_null(thd: &Thd, to: &Field, row: &mut Record, is_null: bool) {
    if is_null && (to.is_nullable() || to.is_tmp_nullable(row)) {
        to.set_null(thd, row);
    } else if !is_null {
        to.set_notnull(row);
    }
}

impl CopyField {
    /// `Copy_field::set`. `from_nullable`: NULL is possible, of the column or of its table in an outer join; `to_tmp_nullable`: `is_tmp_nullable` of the
    /// target; `is_next_number`: it is `TABLE::next_number_field`.
    pub fn new(
        thd: &Thd,
        to: &Field,
        from: &Field,
        from_nullable: bool,
        to_tmp_nullable: bool,
        is_next_number: bool,
    ) -> CopyField {
        let null = match () {
            () if to.field_type() == FieldType::Null => CopyNull::Skip,
            () if from_nullable && (to.is_nullable() || to_tmp_nullable) => CopyNull::Null,
            () if from_nullable && to.field_type() == FieldType::Timestamp => CopyNull::Timestamp,
            () if from_nullable && is_next_number => CopyNull::NextNumber,
            () if from_nullable => CopyNull::NotNull,
            () if to.is_nullable() => CopyNull::MaybeNull,
            () => CopyNull::Never,
        };
        CopyField {
            null,
            value: get_copy_func(thd, to, from),
        }
    }

    /// `invoke_do_copy`. `from_null_row`: `TABLE::null_row` of the source. To copy back (`reverse`) give the fields the other way round.
    pub fn copy(
        self,
        thd: &mut Thd,
        to: &Field,
        to_row: &mut Record,
        from: &Field,
        from_row: &Record,
        from_null_row: bool,
        next_number: Option<&Cell<bool>>,
    ) {
        if self.null == CopyNull::Skip {
            return;
        }
        if self.null != CopyNull::MaybeNull && self.null != CopyNull::Never && (from_null_row || from.is_null(from_row))
        {
            match self.null {
                CopyNull::Null => {
                    set_to_is_null(thd, to, to_row, true);
                    let _ = to.reset(to_row);
                }
                CopyNull::Timestamp => to.store_now(thd, to_row),
                CopyNull::NextNumber => {
                    if let Some(explicit) = next_number {
                        explicit.set(false);
                    }
                    let _ = to.reset(to_row);
                }
                _ if to.reset(to_row) == Status::ErrNullConstraintViolation => {
                    let _ = thd.my_error(errors::ER_INVALID_USE_OF_NULL, &[]);
                }
                _ => {
                    to.set_warning(thd, Severity::Warning, errors::WARN_DATA_TRUNCATED, 1);
                }
            }
            return;
        }
        if matches!(self.null, CopyNull::Null | CopyNull::MaybeNull) {
            set_to_is_null(thd, to, to_row, false);
        }
        // An error is in the diagnostics area.
        let _ = self.value.copy(thd, to, to_row, from, from_row);
    }
}

/// `Copy_field::get_copy_func`
fn get_copy_func(thd: &Thd, to: &Field, from: &Field) -> CopyValue {
    use FieldType::*;
    let (to_type, from_type) = (to.field_type(), from.field_type());
    let (to_real, from_real) = (to.real_type(), from.real_type());
    let temporal = |t: FieldType| t.is_temporal() && t != Year;
    if to.is_array() && from.is_array() {
        return CopyValue::Blob;
    }
    if let FieldKind::Geometry {
        geometry_type: to_geom,
        srid,
    } = to.kind
    {
        let FieldKind::Geometry {
            geometry_type: from_geom,
            srid: from_srid,
        } = from.kind
        else {
            return CopyValue::ConvBlob;
        };
        let same = to.is_nullable() == from.is_nullable() && (srid.is_none() || srid == from_srid);
        return if same && (to_geom == from_geom || is_subtype_of(from_geom, to_geom)) {
            CopyValue::Eq
        } else {
            CopyValue::ConvBlob
        };
    }
    if to.is_blob() {
        if !from.is_blob() || from.charset != to.charset || (to_type == Json) != (from_type == Json) {
            return CopyValue::ConvBlob;
        }
        if from.pack_length() != to.pack_length() || from_real == Vector || to_real == Vector {
            return CopyValue::Blob;
        }
        return CopyValue::Eq;
    }
    if to_real == Bit || from_real == Bit {
        return CopyValue::Int;
    }
    if to.result_type() == ItemResult::Decimal {
        return CopyValue::Decimal;
    }
    if from.result_type() != ItemResult::String {
        if to_real == from_real && to.pack_length() == from.pack_length() && to.eq_def(from) {
            return CopyValue::Eq;
        }
        return match to.result_type() {
            ItemResult::String => CopyValue::String,
            ItemResult::Int => CopyValue::Int,
            _ => CopyValue::Real,
        };
    }
    if temporal(from_type) {
        if temporal(to_type) {
            return CopyValue::Temporal;
        }
        match to.result_type() {
            ItemResult::Int => return CopyValue::Int,
            ItemResult::Real => return CopyValue::Real,
            _ => {}
        }
    }
    let modes = session::MODE_NO_ZERO_IN_DATE | session::MODE_NO_ZERO_DATE | session::MODE_INVALID_DATES;
    let checked = thd.variables.sql_mode & modes != 0 && to_type == Date || to_type == Datetime;
    let is_enum = |t| matches!(t, Enum | Set);
    if to_real != from_real || to.dec != from.dec || checked {
        return if is_enum(from_real) && to.result_type() != ItemResult::String {
            CopyValue::Int
        } else {
            CopyValue::String
        };
    }
    if is_enum(to_real) {
        return match to.eq_def(from) {
            true => CopyValue::Eq,
            false if to_real == Enum => CopyValue::Enum,
            false => CopyValue::String,
        };
    }
    if to.charset != from.charset {
        return CopyValue::String;
    }
    if to_real == Varchar {
        return if to.length_bytes() == from.length_bytes() {
            CopyValue::Varstring
        } else {
            CopyValue::String
        };
    }
    match to.pack_length().cmp(&from.pack_length()) {
        Ordering::Less if from.charset.mbmaxlen == 1 => CopyValue::CutString,
        Ordering::Less => CopyValue::CutStringComplex,
        Ordering::Greater if to.charset == my_charset_bin => CopyValue::ExpandBinary,
        Ordering::Greater => CopyValue::ExpandString,
        Ordering::Equal => CopyValue::Eq,
    }
}

/// `copy_field_varstring`: what is cut are characters without a look at what they are.
fn varstring_to_copy<'r>(thd: &mut Thd, to: &Field, from: &Field, row: &'r Record) -> &'r [u8] {
    let data = from.string_data(row);
    let room = to.row_pack_length() as usize;
    if from.row_pack_length() as usize <= room {
        return data;
    }
    let mbmaxlen = from.charset.mbmaxlen as usize;
    let length = match mbmaxlen {
        1 => data.len().min(room),
        _ => from.charset.well_formed_len(data, room / mbmaxlen).0,
    };
    if length < data.len() && thd.check_for_truncated_fields != CheckFields::Ignore {
        to.set_warning(thd, Severity::Warning, errors::WARN_DATA_TRUNCATED, 1);
    }
    &data[..length]
}

impl CopyValue {
    fn copy(
        self,
        thd: &mut Thd,
        to: &Field,
        to_row: &mut Record,
        from: &Field,
        from_row: &Record,
    ) -> Result<(), Reported> {
        let from_at = from.offset as usize;
        let (to_length, from_length) = (to.pack_length() as usize, from.pack_length() as usize);
        let bytes = |n: usize| &from_row.buf[from_at..from_at + n];
        let at = to.offset as usize;
        let status = match self {
            CopyValue::Eq => {
                let n = from.pack_length_in_rec() as usize;
                to_row.buf[at..at + n].copy_from_slice(bytes(n));
                if from.is_blob() {
                    to_row.blobs[to.blob_index as usize].clone_from(&from_row.blobs[from.blob_index as usize]);
                }
                Status::Ok
            }
            CopyValue::Blob => {
                let data = from.blob_data(from_row);
                let length = data.len().min(to.max_data_length() as usize);
                to.set_blob_data(to_row, &data[..length]);
                if length < data.len() {
                    let code = if thd.is_strict_mode() {
                        errors::ER_DATA_TOO_LONG
                    } else {
                        errors::WARN_DATA_TRUNCATED
                    };
                    to.set_warning(thd, Severity::Warning, code, 1);
                }
                Status::Ok
            }
            CopyValue::Enum if from.val_int(thd, from_row)? == 0 => {
                to.store_type(to_row, 0);
                Status::Ok
            }
            CopyValue::ConvBlob | CopyValue::String | CopyValue::Enum => {
                let mut text = Buf::new();
                from.val_str_into(thd, from_row, &mut text)?;
                to.store_str(thd, to_row, text.as_bytes(), text.charset())
            }
            CopyValue::Int => {
                let value = from.val_int(thd, from_row)?;
                to.store_int(thd, to_row, value, from.flags & UNSIGNED_FLAG != 0)
            }
            CopyValue::Real => {
                let value = from.val_real(thd, from_row)?;
                to.store_real(thd, to_row, value)
            }
            CopyValue::Decimal => {
                let value = from.val_decimal(thd, from_row)?;
                to.store_decimal(thd, to_row, &value)
            }
            CopyValue::Temporal => {
                let value = read_temporal(thd, from, from_row)?;
                value.store(thd, to, to_row, &SqlString::default(), Saving::default())
            }
            CopyValue::Varstring => {
                let data = varstring_to_copy(thd, to, from, from_row);
                to.store_str(thd, to_row, data, from.charset)
            }
            CopyValue::CutString | CopyValue::CutStringComplex => {
                let (cs, whole) = (from.charset, bytes(from_length));
                let (mut length, mut is_wrong) = (to_length, false);
                if self == CopyValue::CutStringComplex {
                    (length, is_wrong) = cs.well_formed_len(whole, to_length / cs.mbmaxlen as usize);
                    length = length.min(to_length);
                }
                to_row.buf[at..at + length].copy_from_slice(&whole[..length]);
                if is_wrong || !field::only_end_space(cs, &whole[length..]) {
                    to.set_warning(thd, Severity::Warning, errors::WARN_DATA_TRUNCATED, 1);
                }
                cs.fill(&mut to_row.buf[at + length..at + to_length], b' '.into());
                Status::Ok
            }
            CopyValue::ExpandBinary | CopyValue::ExpandString => {
                let value = &mut to_row.buf[at..at + to_length];
                value[..from_length].copy_from_slice(bytes(from_length));
                let fill = if self == CopyValue::ExpandBinary { 0 } else { b' ' };
                from.charset.fill(&mut value[from_length..], fill.into());
                Status::Ok
            }
        };
        let _ = status;
        Ok(())
    }
}
