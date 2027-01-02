// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/field.h, sql/field.cc.

//! The operations of every field: `store_…` and `val_…`, `reset`, defaults; comparing, sort keys, key images, packed values.

use crate::field::order;
use crate::field_num::{double_to_longlong_cut, first, int_at};
use crate::field_str::{enum_at, prefix, varstring_at};
use crate::*;
use mysys::decimal::{bin2decimal, decimal2bin};
use mysys::my_decimal::my_decimal_get_binary_size;
use mysys::my_time::{MyTimeFlags, TIME_to_double, TIME_to_ulonglong_round};
use mysys::{DateVal, DatetimeVal, MyDecimal, MysqlTime, TimeVal};
use session::sql_time::*;
use session::{MODE_PAD_CHAR_TO_FULL_LENGTH, Reported, SqlMode, Thd};
use std::cmp::Ordering;
use strings::*;

type Status = TypeConversionStatus;

/// What a geometry waits for its crate with.
#[cold]
fn not_supported(thd: &mut Thd, what: &str) -> Reported {
    thd.my_error(errors::ER_NOT_SUPPORTED_YET, &[what.into()])
}

/// Storing: after it the value is not NULL only if the caller has said so (`set_notnull`).
impl Field {
    /// `store(const char *, size_t, const CHARSET_INFO *)`
    pub fn store_str(&self, thd: &mut Thd, row: &mut Record, from: &[u8], cs: &CharsetInfo) -> Status {
        match self.kind {
            FieldKind::String | FieldKind::Varstring { .. } | FieldKind::Blob { .. } => {
                self.longstr_store(thd, row, from, cs)
            }
            FieldKind::Tiny | FieldKind::Short | FieldKind::Medium | FieldKind::Long | FieldKind::Longlong => {
                self.int_store_str(thd, row, from, cs)
            }
            FieldKind::Float { .. } | FieldKind::Double { .. } => self.real_store_str(thd, row, from, cs),
            FieldKind::NewDecimal { .. } => self.decimal_store_str(thd, row, from, cs),
            FieldKind::Year => self.year_store_str(thd, row, from, cs),
            FieldKind::Date | FieldKind::Time | FieldKind::Datetime | FieldKind::Timestamp => {
                self.temporal_store_str(thd, row, from, cs)
            }
            FieldKind::Enum { .. } | FieldKind::Set { .. } => self.enum_store_str(thd, row, from, cs),
            FieldKind::Bit { .. } | FieldKind::BitAsChar => self.bit_store_str(thd, row, from),
            FieldKind::Vector => self.vector_store(thd, row, from, cs),
            FieldKind::Null => Status::Ok,
            FieldKind::Json => self.json_store_str(thd, row, from, cs),
            FieldKind::TypedArray { .. } => {
                let _ = not_supported(thd, "a multi-valued key");
                Status::ErrBadValue
            }
            FieldKind::Geometry { geometry_type, srid } => self.geom_store(thd, row, from, geometry_type, srid),
        }
    }

    /// `Field_geom::store_internal`
    fn geom_store(&self, thd: &mut Thd, row: &mut Record, from: &[u8], of: GeometryType, srid: Option<u32>) -> Status {
        let found = from.first_chunk().map_or(0, |bytes| u32::from_le_bytes(*bytes));
        let wanted = srid.unwrap_or(found);
        let _ = if !gis::wkb::is_well_formed(from, gis::GeometryType::from_number(of as u32)) {
            thd.my_error(errors::ER_CANT_CREATE_GEOMETRY_OBJECT, &[])
        } else if found != wanted {
            let args = [self.field_name.as_str().into(), found.into(), wanted.into()];
            thd.my_error(errors::ER_WRONG_SRID_FOR_COLUMN, &args)
        } else {
            self.set_blob_data(row, from);
            return Status::Ok;
        };
        self.set_blob_data(row, b"");
        Status::ErrBadValue
    }

    /// `store` of a number in a type that takes none.
    #[cold]
    fn store_number_failed(&self, thd: &mut Thd, size: usize) -> Status {
        let _ = match self.kind {
            FieldKind::Vector => thd.my_error(
                errors::ER_DATA_INCOMPATIBLE_WITH_VECTOR,
                &["numeric".into(), size.into()],
            ),
            FieldKind::Geometry { .. } => thd.my_error(errors::ER_CANT_CREATE_GEOMETRY_OBJECT, &[]),
            _ => {
                let column = format!("{}.{}", self.table_name, self.field_name);
                let args = ["not a JSON text, may need CAST".into(), 0u32.into(), (&column).into()];
                thd.my_error(errors::ER_INVALID_JSON_TEXT, &args)
            }
        };
        Status::ErrBadValue
    }

    /// `store(longlong, bool)`
    pub fn store_int(&self, thd: &mut Thd, row: &mut Record, nr: i64, unsigned: bool) -> Status {
        match self.kind {
            FieldKind::Tiny | FieldKind::Short | FieldKind::Medium | FieldKind::Long | FieldKind::Longlong => {
                self.num_store_int(thd, row, nr, unsigned)
            }
            FieldKind::Float { .. } | FieldKind::Double { .. } => {
                self.real_store_real(thd, row, if unsigned { nr as u64 as f64 } else { nr as f64 })
            }
            FieldKind::NewDecimal { .. } => {
                let mut value = if unsigned {
                    MyDecimal::from(nr as u64)
                } else {
                    MyDecimal::from(nr)
                };
                self.store_internal_with_error_check(thd, row, 0, &mut value)
            }
            FieldKind::Year => self.year_store_int(thd, row, nr),
            FieldKind::Date | FieldKind::Time | FieldKind::Datetime | FieldKind::Timestamp => {
                self.temporal_store_int(thd, row, nr, unsigned)
            }
            FieldKind::String | FieldKind::Varstring { .. } | FieldKind::Blob { .. } => {
                self.longstr_store_int(thd, row, nr, unsigned)
            }
            FieldKind::Enum { .. } | FieldKind::Set { .. } => self.enum_store_int(thd, row, nr),
            FieldKind::Bit { .. } | FieldKind::BitAsChar => self.bit_store_str(thd, row, &nr.to_be_bytes()),
            FieldKind::Null => Status::Ok,
            _ => self.store_number_failed(thd, 8),
        }
    }

    /// `store(double)`
    pub fn store_real(&self, thd: &mut Thd, row: &mut Record, nr: f64) -> Status {
        match self.kind {
            FieldKind::Float { .. } | FieldKind::Double { .. } => self.real_store_real(thd, row, nr),
            FieldKind::Tiny | FieldKind::Short | FieldKind::Medium | FieldKind::Long | FieldKind::Longlong => {
                self.int_store_real(thd, row, nr)
            }
            FieldKind::NewDecimal { .. } => self.decimal_store_real(thd, row, nr),
            FieldKind::Year => self.year_store_real(thd, row, nr),
            FieldKind::Date | FieldKind::Time | FieldKind::Datetime | FieldKind::Timestamp => {
                self.temporal_store_real(thd, row, nr)
            }
            FieldKind::String | FieldKind::Varstring { .. } | FieldKind::Blob { .. } => {
                self.str_store_real(thd, row, nr)
            }
            FieldKind::Enum { .. } | FieldKind::Set { .. } | FieldKind::Bit { .. } | FieldKind::BitAsChar => {
                self.store_int(thd, row, double_to_longlong_cut(nr), false)
            }
            FieldKind::Null => Status::Ok,
            _ => self.store_number_failed(thd, 8),
        }
    }

    pub fn store_decimal(&self, thd: &mut Thd, row: &mut Record, value: &MyDecimal) -> Status {
        match self.kind {
            FieldKind::NewDecimal { .. } => self.store_value(thd, row, value),
            FieldKind::Tiny
            | FieldKind::Short
            | FieldKind::Medium
            | FieldKind::Long
            | FieldKind::Longlong
            | FieldKind::Year
            | FieldKind::Bit { .. }
            | FieldKind::BitAsChar => {
                let unsigned = self.is_unsigned() || !self.is_num();
                let (nr, overflow) = self.convert_decimal2longlong(thd, value, unsigned);
                let status = self.store_int(thd, row, nr, unsigned);
                if overflow { Status::WarnOutOfRange } else { status }
            }
            FieldKind::Float { .. } | FieldKind::Double { .. } => {
                self.real_store_real(thd, row, mysys::my_decimal::my_decimal2double(value))
            }
            FieldKind::Date | FieldKind::Time | FieldKind::Datetime | FieldKind::Timestamp => {
                self.temporal_store_decimal(thd, row, value)
            }
            FieldKind::String | FieldKind::Varstring { .. } | FieldKind::Blob { .. } => {
                let mut text = SqlString::new(my_charset_latin1);
                my_decimal2string(thd, mysys::decimal::E_DEC_FATAL_ERROR, value, 0, 0, &mut text);
                self.longstr_store(thd, row, text.as_bytes(), my_charset_latin1)
            }
            FieldKind::Enum { .. } | FieldKind::Set { .. } => self.enum_store_decimal(thd, row, value),
            FieldKind::Null => Status::Ok,
            // sizeof(my_decimal)
            _ => self.store_number_failed(thd, 64),
        }
    }

    /// The text of a date or time, for the types that take it as text.
    fn store_time_text(&self, thd: &mut Thd, row: &mut Record, t: &MysqlTime, dec: u32) -> Status {
        let mut text = SqlString::new(my_charset_latin1);
        my_TIME_to_str(t, &mut text, dec);
        let cs = if self.charset.is_ascii_based() {
            self.charset
        } else {
            my_charset_latin1
        };
        self.store_str(thd, row, text.as_bytes(), cs)
    }

    fn takes_no_time(&self) -> bool {
        matches!(self.kind, FieldKind::Json | FieldKind::TypedArray { .. })
    }

    /// `store_time(Time_val, uint8)`: a TIME with `dec` digits of its fraction.
    pub fn store_time(&self, thd: &mut Thd, row: &mut Record, time: TimeVal, dec: u8) -> Status {
        match self.kind {
            _ if self.is_temporal() => self.temporal_store_time(thd, row, time, dec),
            FieldKind::Year => {
                let date = time_to_date(thd, time);
                self.year_store_int(thd, row, date.year().into())
            }
            FieldKind::NewDecimal { .. } => {
                let mut value = MyDecimal::ZERO;
                mysys::my_decimal::time_to_decimal(time, &mut value);
                self.store_value(thd, row, &value)
            }
            FieldKind::Float { .. } | FieldKind::Double { .. } => self.real_store_real(thd, row, time.to_double()),
            _ if self.is_num() => self.int_store_real(thd, row, time.to_int_rounded() as f64),
            _ if self.takes_no_time() => self.store_number_failed(thd, 0),
            _ => self.store_time_text(thd, row, &time.into(), dec.into()),
        }
    }

    pub fn store_date(&self, thd: &mut Thd, row: &mut Record, date: DateVal) -> Status {
        match self.kind {
            _ if self.is_temporal() => self.temporal_store_date(thd, row, date),
            FieldKind::Year => self.year_store_int(thd, row, date.year().into()),
            FieldKind::NewDecimal { .. } => {
                let mut value = MyDecimal::ZERO;
                mysys::my_decimal::date_to_decimal(date, &mut value);
                self.store_value(thd, row, &value)
            }
            _ if self.is_num() => self.store_real(thd, row, date.to_int().into()),
            _ if self.takes_no_time() => self.store_number_failed(thd, 0),
            _ => self.store_time_text(thd, row, &date.into(), 0),
        }
    }

    /// `store_time(MYSQL_TIME *, uint8)`: a DATETIME with `dec` digits of its fraction.
    pub fn store_datetime(&self, thd: &mut Thd, row: &mut Record, t: &DatetimeVal, dec: u8) -> Status {
        match self.kind {
            _ if self.is_temporal() => self.temporal_store_datetime(thd, row, t),
            FieldKind::Year => self.year_store_int(thd, row, t.year.into()),
            FieldKind::NewDecimal { .. } => {
                let mut value = MyDecimal::ZERO;
                mysys::my_decimal::datetime_to_decimal(t, &mut value);
                self.store_value(thd, row, &value)
            }
            FieldKind::Float { .. } | FieldKind::Double { .. } => self.real_store_real(thd, row, TIME_to_double(t)),
            _ if self.is_num() => {
                let mut warnings = 0;
                let nr = TIME_to_ulonglong_round(t, &mut warnings) as i64;
                propagate_datetime_overflow(thd, &mut warnings);
                self.num_store_int(thd, row, nr, false)
            }
            _ if self.takes_no_time() => self.store_number_failed(thd, 0),
            _ => self.store_time_text(thd, row, t, dec.min(6).into()),
        }
    }

    /// `store_packed`: what `val_date_temporal` gave, or an integer.
    pub fn store_packed(&self, thd: &mut Thd, row: &mut Record, nr: i64) -> Status {
        if self.is_temporal() {
            self.temporal_store_packed(thd, row, nr)
        } else {
            self.store_int(thd, row, nr, false)
        }
    }

    /// `constant_default->save_in_field`
    pub fn store_constant(&self, thd: &mut Thd, row: &mut Record, value: &ConstantValue) -> Status {
        if !matches!(value, ConstantValue::Null) {
            self.set_notnull(row);
        }
        match value {
            ConstantValue::Null => {
                self.set_null(thd, row);
                self.reset(row)
            }
            ConstantValue::Int { value, unsigned } => self.store_int(thd, row, *value, *unsigned),
            ConstantValue::Real(nr) => self.store_real(thd, row, *nr),
            ConstantValue::Decimal(value) => self.store_decimal(thd, row, value),
            ConstantValue::Str(s) => self.store_str(thd, row, s.as_bytes(), s.charset()),
            ConstantValue::Time(time, dec) => self.store_time(thd, row, *time, *dec),
            ConstantValue::Date(date) => self.store_date(thd, row, *date),
            ConstantValue::Datetime(t, dec) => self.store_datetime(thd, row, t, *dec),
        }
    }

    /// `reset`: the value that stands for none: 0, an empty text, the zero date.
    pub fn reset(&self, row: &mut Record) -> Status {
        let at = self.offset as usize;
        match self.kind {
            FieldKind::String => {
                let fill = if self.has_charset() { b' ' as u32 } else { 0 };
                self.charset
                    .fill(&mut row.buf[at..at + self.field_length as usize], fill);
            }
            FieldKind::NewDecimal { precision, .. } => {
                let to = &mut row.buf[at..at + self.pack_length() as usize];
                decimal2bin(&MyDecimal::ZERO, to, precision.into(), self.dec.into());
            }
            FieldKind::Time => TimeVal::ZERO.store_time(&mut row.buf[at..], self.dec.into()),
            FieldKind::Datetime => {
                mysys::my_time::my_datetime_packed_to_binary(0, &mut row.buf[at..], self.dec.into());
            }
            _ => {
                row.buf[at..at + self.pack_length_in_rec() as usize].fill(0);
                self.bit_set_odd_bits(row, 0);
                if self.is_blob() {
                    row.blobs[self.blob_index as usize].clear();
                    if matches!(self.kind, FieldKind::Geometry { .. }) && !self.is_nullable() {
                        return Status::ErrNullConstraintViolation;
                    }
                }
            }
        }
        Status::Ok
    }

    /// `copy_data`: value and NULL from another row of the table.
    pub fn copy_data(&self, row: &mut Record, from: &Record) {
        let range = self.offset as usize..(self.offset + self.pack_length_in_rec()) as usize;
        row.buf[range.clone()].copy_from_slice(&from.buf[range]);
        self.bit_set_odd_bits(row, self.bit_odd_bits(from));
        if self.is_blob() {
            row.blobs[self.blob_index as usize].clone_from(&from.blobs[self.blob_index as usize]);
        }
        if self.null_bit != 0 {
            let at = self.null_offset as usize;
            row.buf[at] = row.buf[at] & !self.null_bit | from.buf[at] & self.null_bit;
        } else {
            self.set_notnull(row);
        }
    }

    /// `set_default`, but for a default that is an expression, which the caller evaluates.
    pub fn set_default(&self, thd: &mut Thd, row: &mut Record, default_values: &Record) {
        if self.has_insert_default_datetime_value_expression() {
            self.store_now(thd, row);
        } else if !self.has_insert_default_general_value_expression() {
            self.copy_data(row, default_values);
        }
    }
}

/// Reading a value that is not NULL. `Err`: strict mode has made a warning an error.
impl Field {
    #[inline]
    pub(crate) fn ptr<'r>(&self, row: &'r Record) -> &'r [u8] {
        &row.buf[self.offset as usize..]
    }

    /// An unsigned value comes as the bits of a `u64`.
    pub fn val_int(&self, thd: &mut Thd, row: &Record) -> Result<i64, Reported> {
        match self.kind {
            _ if self.is_num() => self.num_val_int(thd, self.ptr(row)),
            _ if self.is_temporal() => self.temporal_val_int(thd, row),
            FieldKind::String | FieldKind::Varstring { .. } | FieldKind::Blob { .. } | FieldKind::Vector => {
                self.longstr_val_int(thd, row)
            }
            FieldKind::Enum { .. } | FieldKind::Set { .. } => Ok(self.enum_val(row) as i64),
            FieldKind::Bit { .. } | FieldKind::BitAsChar => Ok(self.bit_val(row) as i64),
            FieldKind::Geometry { .. } => self.longstr_val_int(thd, row),
            FieldKind::Null => Ok(0),
            _ => self.json_val_int(thd, row),
        }
    }

    pub fn val_real(&self, thd: &mut Thd, row: &Record) -> Result<f64, Reported> {
        match self.kind {
            _ if self.is_num() => Ok(self.num_val_real(thd, self.ptr(row))),
            _ if self.is_temporal() => Ok(self.temporal_val_real(thd, row)),
            FieldKind::String | FieldKind::Varstring { .. } | FieldKind::Blob { .. } | FieldKind::Vector => {
                self.longstr_val_real(thd, row)
            }
            FieldKind::Enum { .. } | FieldKind::Set { .. } => Ok(self.enum_val(row) as i64 as f64),
            FieldKind::Bit { .. } | FieldKind::BitAsChar => Ok(self.bit_val(row) as f64),
            FieldKind::Geometry { .. } => self.longstr_val_real(thd, row),
            FieldKind::Null => Ok(0.0),
            _ => self.json_val_real(thd, row),
        }
    }

    pub fn val_decimal(&self, thd: &mut Thd, row: &Record) -> Result<MyDecimal, Reported> {
        let value = match self.kind {
            _ if self.is_num() => self.num_val_decimal(thd, self.ptr(row)),
            _ if self.is_temporal() => self.temporal_val_decimal(thd, row),
            FieldKind::Enum { .. } | FieldKind::Set { .. } => MyDecimal::from(self.enum_val(row) as i64),
            FieldKind::Bit { .. } | FieldKind::BitAsChar => self.bit_val_decimal(row),
            FieldKind::Null => MyDecimal::ZERO,
            FieldKind::Json | FieldKind::TypedArray { .. } => return self.json_val_decimal(thd, row),
            _ => return self.longstr_val_decimal(thd, row),
        };
        thd.check_error()?;
        Ok(value)
    }

    /// `val_str`: the text, whose character set is `self.charset`. It lies in the row where it can, else in `buf`.
    pub fn val_str<'a>(&'a self, thd: &mut Thd, row: &'a Record, buf: &'a mut SqlString) -> Result<&'a [u8], Reported> {
        match self.kind {
            FieldKind::Varstring { length_bytes } => return Ok(varstring_at(self.ptr(row), length_bytes.into())),
            FieldKind::String => return Ok(self.char_value(thd.variables.sql_mode, row)),
            FieldKind::Blob { .. } | FieldKind::Vector | FieldKind::Geometry { .. } => return Ok(self.blob_data(row)),
            FieldKind::Enum { .. } | FieldKind::Set { .. } => return Ok(self.enum_val_str(row, buf)),
            FieldKind::Bit { .. } | FieldKind::BitAsChar => {
                let length = self.pack_length().min(8) as usize;
                buf.copy_from(&self.bit_val(row).to_be_bytes()[8 - length..], my_charset_bin);
            }
            FieldKind::Null => return Ok(b""),
            FieldKind::Json | FieldKind::TypedArray { .. } => self.json_val_str(thd, row, buf)?,
            _ if self.is_num() => self.num_val_str(thd, self.ptr(row), buf),
            _ => self.temporal_val_str(thd, row, buf),
        }
        thd.check_error()?;
        Ok(buf.as_bytes())
    }

    /// `val_str` into a string of its own.
    pub fn val_str_into(&self, thd: &mut Thd, row: &Record, out: &mut SqlString) -> Result<(), Reported> {
        if self.is_num()
            || self.is_temporal()
            || matches!(
                self.kind,
                FieldKind::Set { .. } | FieldKind::Bit { .. } | FieldKind::Json | FieldKind::TypedArray { .. }
            )
        {
            self.val_str(thd, row, out)?;
        } else {
            out.copy_from(self.val_str(thd, row, &mut SqlString::default())?, self.charset);
        }
        Ok(())
    }

    /// The text as a string, for the conversions that read one.
    fn as_string(&self, thd: &mut Thd, row: &Record) -> Result<SqlString, Reported> {
        let mut text = SqlString::new(self.charset);
        self.val_str_into(thd, row, &mut text)?;
        Ok(text)
    }

    /// `val_date`; `None` is NULL.
    pub fn val_date(&self, thd: &mut Thd, row: &Record, flags: MyTimeFlags) -> Result<Option<DateVal>, Reported> {
        match self.kind {
            FieldKind::Json | FieldKind::TypedArray { .. } => self.json_val_date(thd, row, flags),
            _ if self.is_temporal() => Ok(self.temporal_val_date(thd, row, flags)),
            FieldKind::Year => Ok(Some(DateVal::new(self.num_val_int(thd, self.ptr(row))? as u32, 1, 1))),
            FieldKind::NewDecimal { .. } => {
                let value = self.num_val_decimal(thd, self.ptr(row));
                decimal_to_date_with_warn(thd, &value, flags)
            }
            FieldKind::Float { .. } | FieldKind::Double { .. } => {
                let nr = self.num_val_real(thd, self.ptr(row));
                double_to_date_with_warn(thd, nr, flags)
            }
            _ if self.is_num() => {
                let nr = self.num_val_int(thd, self.ptr(row))?;
                int_to_date_with_warn(thd, nr, flags)
            }
            _ => {
                let text = self.as_string(thd, row)?;
                str_to_date_with_warn(thd, &text, flags)
            }
        }
    }

    pub fn val_datetime(
        &self,
        thd: &mut Thd,
        row: &Record,
        flags: MyTimeFlags,
    ) -> Result<Option<DatetimeVal>, Reported> {
        match self.kind {
            FieldKind::Json | FieldKind::TypedArray { .. } => self.json_val_datetime(thd, row, flags),
            _ if self.is_temporal() => Ok(self.temporal_val_datetime(thd, row, flags)),
            FieldKind::Year => {
                let year = self.num_val_int(thd, self.ptr(row))? as u32;
                Ok(Some(MysqlTime {
                    year,
                    month: 1,
                    day: 1,
                    ..MysqlTime::ZERO_DATETIME
                }))
            }
            FieldKind::NewDecimal { .. } => {
                let value = self.num_val_decimal(thd, self.ptr(row));
                decimal_to_datetime_with_warn(thd, &value, flags)
            }
            FieldKind::Float { .. } | FieldKind::Double { .. } => {
                let nr = self.num_val_real(thd, self.ptr(row));
                double_to_datetime_with_warn(thd, nr, flags)
            }
            _ if self.is_num() => {
                let nr = self.num_val_int(thd, self.ptr(row))?;
                int_to_datetime_with_warn(thd, nr, flags)
            }
            _ => {
                let text = self.as_string(thd, row)?;
                str_to_datetime_with_warn(thd, &text, flags)
            }
        }
    }

    pub fn val_time(&self, thd: &mut Thd, row: &Record) -> Result<Option<TimeVal>, Reported> {
        match self.kind {
            FieldKind::Json | FieldKind::TypedArray { .. } => self.json_val_time(thd, row),
            _ if self.is_temporal() => Ok(Some(self.temporal_val_time(thd, row))),
            FieldKind::Year => Ok(Some(TimeVal::ZERO)),
            FieldKind::NewDecimal { .. } => {
                let value = self.num_val_decimal(thd, self.ptr(row));
                decimal_to_time_with_warn(thd, &value)
            }
            FieldKind::Float { .. } | FieldKind::Double { .. } => {
                let nr = self.num_val_real(thd, self.ptr(row));
                double_to_time_with_warn(thd, nr)
            }
            _ if self.is_num() => {
                let nr = self.num_val_int(thd, self.ptr(row))?;
                int_to_time_with_warn(thd, nr)
            }
            _ => {
                let text = self.as_string(thd, row)?;
                str_to_time_with_warn(thd, &text)
            }
        }
    }
}

/// Comparing. `sql_mode` decides whether the spaces at the end of a CHAR count where the collation has no padding.
impl Field {
    /// `cmp`: the values of two rows, both not NULL.
    #[inline]
    pub fn cmp(&self, sql_mode: SqlMode, a: &Record, b: &Record) -> Ordering {
        match self.kind {
            FieldKind::Bit { .. } => self.bit_val(a).cmp(&self.bit_val(b)),
            _ if self.is_blob() => self.cmp_max(sql_mode, a, b, u32::MAX),
            _ => self.cmp_ptr(sql_mode, self.ptr(a), self.ptr(b)),
        }
    }

    /// `cmp_max`: only the first bytes of a VARCHAR or blob.
    pub fn cmp_max(&self, sql_mode: SqlMode, a: &Record, b: &Record, max_length: u32) -> Ordering {
        if self.is_blob() || matches!(self.kind, FieldKind::Varstring { .. }) {
            let cut = |s: &[u8]| s.len().min(max_length as usize);
            let (a, b) = (self.string_data(a), self.string_data(b));
            return order(self.charset_of_bytes().strnncollsp(&a[..cut(a)], &b[..cut(b)]));
        }
        self.cmp(sql_mode, a, b)
    }

    /// `cmp` of two values outside of a row, for the types that are no blob and have no odd bits; `a` and `b` begin with them.
    #[inline]
    pub fn cmp_ptr(&self, sql_mode: SqlMode, a: &[u8], b: &[u8]) -> Ordering {
        match self.kind {
            FieldKind::Tiny | FieldKind::Short | FieldKind::Medium | FieldKind::Long | FieldKind::Longlong => {
                let unsigned = self.is_unsigned();
                let (a, b) = (int_at(&self.kind, unsigned, a), int_at(&self.kind, unsigned, b));
                if unsigned {
                    (a as u64).cmp(&(b as u64))
                } else {
                    a.cmp(&b)
                }
            }
            FieldKind::Year => a[0].cmp(&b[0]),
            FieldKind::Float { .. } => {
                let nr = |ptr| f32::from_le_bytes(first(ptr));
                nr(a).partial_cmp(&nr(b)).unwrap_or(Ordering::Equal)
            }
            FieldKind::Double { .. } => {
                let nr = |ptr| f64::from_le_bytes(first(ptr));
                nr(a).partial_cmp(&nr(b)).unwrap_or(Ordering::Equal)
            }
            FieldKind::Date => DateVal::load_date(a).cmp(&DateVal::load_date(b)),
            FieldKind::Enum { packlength, .. } | FieldKind::Set { packlength, .. } => {
                let nr = |ptr| enum_at(ptr, packlength.into()) as i64;
                nr(a).cmp(&nr(b))
            }
            FieldKind::Varstring { length_bytes } => {
                let value = |ptr| varstring_at(ptr, length_bytes.into());
                order(self.charset.strnncollsp(value(a), value(b)))
            }
            FieldKind::String => {
                let (cs, length) = (self.charset, self.field_length as usize);
                let strip = cs.pad_attribute == Pad::NoPad && sql_mode & MODE_PAD_CHAR_TO_FULL_LENGTH == 0;
                let value = |ptr: &'_ [u8]| -> usize {
                    // The value of a key may be the start of the column alone.
                    let s = &ptr[..length.min(ptr.len())];
                    let s = if cs.mbmaxlen != 1 {
                        prefix(cs, s, s.len() / cs.mbmaxlen as usize)
                    } else {
                        s
                    };
                    if strip { cs.lengthsp(s) } else { s.len() }
                };
                order(cs.strnncollsp(&a[..value(a)], &b[..value(b)]))
            }
            FieldKind::Null => Ordering::Equal,
            _ => {
                let length = self.pack_length() as usize;
                a[..length].cmp(&b[..length])
            }
        }
    }

    /// `cmp_binary`: whether the bytes of two rows differ; unlike `cmp`, no letters are equal.
    pub fn cmp_binary(&self, a: &Record, b: &Record, max_length: u32) -> Ordering {
        let cut = |s: &'_ [u8]| s.len().min(max_length as usize);
        match self.kind {
            FieldKind::Bit { .. } => self.bit_val(a).cmp(&self.bit_val(b)),
            FieldKind::Varstring { .. } => {
                let (a, b) = (self.string_data(a), self.string_data(b));
                let (a, b) = (&a[..cut(a)], &b[..cut(b)]);
                if a.len() != b.len() {
                    Ordering::Greater
                } else {
                    a.cmp(b)
                }
            }
            FieldKind::Json => self.json_ref(a).compare(self.json_ref(b), None),
            _ if self.is_blob() => {
                let (a, b) = (self.blob_data(a), self.blob_data(b));
                a[..cut(a)].cmp(&b[..cut(b)])
            }
            _ => {
                let length = self.pack_length() as usize;
                self.ptr(a)[..length].cmp(&self.ptr(b)[..length])
            }
        }
    }

    /// `key_cmp(str, length)`: the value of a row with a part of a key, of which `length` bytes count.
    pub fn key_cmp(&self, sql_mode: SqlMode, row: &Record, key: &[u8], length: usize) -> Ordering {
        match self.kind {
            FieldKind::Bit { bit_len, .. } => {
                let (odd, key) = if bit_len > 0 { (key[0], &key[1..]) } else { (0, key) };
                let whole = length - (bit_len > 0) as usize;
                let bytes = || self.ptr(row)[..whole].cmp(&key[..whole]);
                self.bit_odd_bits(row).cmp(&odd).then_with(bytes)
            }
            FieldKind::Varstring { .. } | FieldKind::Blob { .. } | FieldKind::Geometry { .. } => {
                let value = prefix(
                    self.charset,
                    self.string_data(row),
                    length / self.charset.mbmaxlen as usize,
                );
                order(self.charset.strnncollsp(value, varstring_at(key, 2)))
            }
            _ => self.cmp_ptr(sql_mode, self.ptr(row), key),
        }
    }

    /// `key_cmp(a, b)`: two parts of keys.
    pub fn key_cmp_keys(&self, sql_mode: SqlMode, a: &[u8], b: &[u8]) -> Ordering {
        match self.kind {
            FieldKind::Bit { .. } => {
                let length = self.pack_length() as usize;
                a[..length].cmp(&b[..length])
            }
            FieldKind::Varstring { .. } | FieldKind::Blob { .. } | FieldKind::Geometry { .. } => {
                order(self.charset.strnncollsp(varstring_at(a, 2), varstring_at(b, 2)))
            }
            _ => self.cmp_ptr(sql_mode, a, b),
        }
    }

    /// `make_sort_key`: writes bytes that compare as the values do and returns their number; no more than `to` has. Of a text only
    /// the first `trunc_pos` characters count, if they are given.
    pub fn make_sort_key(&self, sql_mode: SqlMode, row: &Record, to: &mut [u8], trunc_pos: Option<u32>) -> usize {
        let ptr = self.ptr(row);
        let sign = if self.is_unsigned() { 0 } else { 0x80 };
        let mut reversed = |length: usize, sign: u8| {
            let n = length.min(to.len());
            for (to, from) in to.iter_mut().zip(ptr[length - n..length].iter().rev()) {
                *to = *from;
            }
            if let Some(high) = to.first_mut() {
                *high ^= sign;
            }
            n
        };
        match self.kind {
            FieldKind::Tiny | FieldKind::Short | FieldKind::Medium | FieldKind::Long | FieldKind::Longlong => {
                reversed(self.pack_length() as usize, sign)
            }
            FieldKind::Year => reversed(1, 0),
            FieldKind::Date => reversed(3, 0),
            FieldKind::Enum { packlength, .. } | FieldKind::Set { packlength, .. } => reversed(packlength.into(), 0),
            FieldKind::Float { .. } => {
                let nr = f32::from_le_bytes(first(ptr));
                // Zero has no sign.
                let bits = if nr == 0.0 { 0 } else { nr.to_bits() as i32 };
                let key = (bits ^ (bits >> 31)) as u32 | (!bits as u32 & 0x8000_0000);
                put_key(to, &key.to_be_bytes())
            }
            FieldKind::Double { .. } => put_key(to, &change_double_for_sort(f64::from_le_bytes(first(ptr)))),
            FieldKind::NewDecimal { .. } | FieldKind::Time | FieldKind::Datetime | FieldKind::Timestamp => {
                let length = self.pack_length() as usize;
                to.get_mut(length..).unwrap_or_default().fill(0);
                put_key(to, &ptr[..length]).max(to.len())
            }
            FieldKind::Bit { .. } | FieldKind::BitAsChar => {
                let length = self.pack_length() as usize;
                put_key(to, &self.bit_val(row).to_be_bytes()[8 - length..])
            }
            FieldKind::Null => to.len(),
            FieldKind::Json | FieldKind::TypedArray { .. } => self.json_ref(row).make_sort_key(to).0,
            _ => {
                let cs = self.charset;
                let trunc_pos = trunc_pos.unwrap_or(self.char_length()) as usize;
                let mut value = prefix(cs, self.string_data(row), trunc_pos);
                let no_pad = cs.pad_attribute == Pad::NoPad;
                let is_char = matches!(self.kind, FieldKind::String);
                if is_char && no_pad && sql_mode & MODE_PAD_CHAR_TO_FULL_LENGTH == 0 {
                    value = &value[..cs.lengthsp(value)];
                }
                let flags = if no_pad && !is_char {
                    0
                } else {
                    MY_STRXFRM_PAD_TO_MAXLEN
                };
                let nweights = if self.is_blob() {
                    to.len() as u32
                } else {
                    self.char_length()
                };
                cs.strnxfrm(to, nweights, value, flags)
            }
        }
    }

    /// `hash`, for PARTITION BY KEY and internal hash tables.
    pub fn hash(&self, row: &Record, nr: &mut u64, nr2: &mut u64) {
        if self.is_null(row) {
            *nr ^= *nr << 1 | 1;
            return;
        }
        match self.kind {
            FieldKind::Bit { .. } | FieldKind::BitAsChar => {
                my_charset_bin.hash_sort(&self.bit_val(row).to_be_bytes(), nr, nr2);
            }
            FieldKind::Varstring { .. } => self.charset.hash_sort(self.string_data(row), nr, nr2),
            // MySQL hashes the length and the pointer, so that no such column can be asked for.
            _ if self.is_blob() => self.charset_of_bytes().hash_sort(self.blob_data(row), nr, nr2),
            _ => self
                .sort_charset()
                .hash_sort(&self.ptr(row)[..self.pack_length() as usize], nr, nr2),
        }
    }
}

/// Writes as much of `key` as there is room for.
#[inline]
fn put_key(to: &mut [u8], key: &[u8]) -> usize {
    let n = key.len().min(to.len());
    to[..n].copy_from_slice(&key[..n]);
    n
}

/// `change_double_for_sort`
pub fn change_double_for_sort(nr: f64) -> [u8; 8] {
    let bits = if nr == 0.0 { 0 } else { nr.to_bits() as i64 };
    ((bits ^ (bits >> 63)) as u64 | (!bits as u64 & 1 << 63)).to_be_bytes()
}

/// The value as a part of a key, and packed.
impl Field {
    /// `get_key_image`: writes the first `length` bytes of the value; a VARCHAR or blob has two bytes of length before it. Returns the
    /// bytes that count; what is behind them is filled up.
    pub fn get_key_image(&self, row: &Record, to: &mut [u8], length: usize) -> usize {
        let cs = self.charset;
        match self.kind {
            FieldKind::String => {
                let value = prefix(cs, self.string_data(row), length / cs.mbmaxlen as usize);
                to[..value.len()].copy_from_slice(value);
                if value.len() < length {
                    cs.fill(&mut to[value.len()..length], cs.pad_char.into());
                }
                value.len()
            }
            FieldKind::Bit { bit_len, .. } => {
                let odd = (bit_len > 0) as usize;
                if odd > 0 {
                    to[0] = self.bit_odd_bits(row);
                }
                let whole = (length - odd).min(self.bytes_in_rec());
                to[odd..odd + whole].copy_from_slice(&self.ptr(row)[..whole]);
                whole + 1
            }
            _ if self.is_blob() || matches!(self.kind, FieldKind::Varstring { .. }) => {
                let value = if self.is_null(row) { b"" } else { self.string_data(row) };
                let value = prefix(cs, value, length / cs.mbmaxlen as usize);
                to[..2].copy_from_slice(&(value.len() as u16).to_le_bytes());
                to[2..2 + value.len()].copy_from_slice(value);
                to[2 + value.len()..2 + length].fill(0);
                2 + value.len()
            }
            _ => {
                to[..length].copy_from_slice(&self.ptr(row)[..length]);
                length
            }
        }
    }

    /// `set_key_image`
    pub fn set_key_image(&self, thd: &mut Thd, row: &mut Record, from: &[u8], length: usize) {
        match self.kind {
            FieldKind::Bit { .. } | FieldKind::BitAsChar => {
                let _ = self.bit_store_str(thd, row, &from[..length]);
            }
            FieldKind::Varstring { .. } => {
                let _ = self.longstr_store(thd, row, varstring_at(from, 2), self.charset);
            }
            _ if self.is_blob() => self.set_blob_data(row, varstring_at(from, 2)),
            _ => {
                let at = self.offset as usize;
                row.buf[at..at + length].copy_from_slice(&from[..length]);
            }
        }
    }

    /// `pack`: appends the value without what it does not need, `max_length` bytes of it at most.
    #[inline]
    pub fn pack(&self, row: &Record, to: &mut Vec<u8>, max_length: usize) {
        if max_length < usize::MAX {
            return self.pack_up_to(row, to, max_length);
        }
        // The common kinds need no place made before, and those of a few bytes no call to copy them.
        fn put<const N: usize>(to: &mut Vec<u8>, from: &[u8]) {
            to.extend_from_slice(from.first_chunk::<N>().expect("a record has its fields"));
        }
        match self.kind {
            FieldKind::Varstring { length_bytes } => {
                let value = self.string_data(row);
                match length_bytes {
                    1 => to.push(value.len() as u8),
                    _ => to.extend_from_slice(&(value.len() as u16).to_le_bytes()),
                }
                to.extend_from_slice(value);
            }
            FieldKind::Tiny | FieldKind::Year => put::<1>(to, self.ptr(row)),
            FieldKind::Short => put::<2>(to, self.ptr(row)),
            FieldKind::Medium | FieldKind::Date => put::<3>(to, self.ptr(row)),
            FieldKind::Long | FieldKind::Float { .. } => put::<4>(to, self.ptr(row)),
            FieldKind::Longlong | FieldKind::Double { .. } => put::<8>(to, self.ptr(row)),
            FieldKind::NewDecimal { .. } | FieldKind::Time | FieldKind::Datetime | FieldKind::Timestamp => {
                to.extend_from_slice(&self.ptr(row)[..self.pack_length() as usize]);
            }
            _ => self.pack_up_to(row, to, max_length),
        }
    }

    fn pack_up_to(&self, row: &Record, to: &mut Vec<u8>, max_length: usize) {
        let at = to.len();
        let most = if self.is_blob() {
            self.blob_packlength() + self.blob_data(row).len()
        } else {
            self.pack_length() as usize + 2
        };
        to.resize(at + most.min(max_length), 0);
        let length = self.pack_into(row, &mut to[at..]);
        to.truncate(at + length);
    }

    /// `pack` into the place `to`, cut at its end; returns the length.
    #[inline]
    pub fn pack_into(&self, row: &Record, to: &mut [u8]) -> usize {
        let ptr = self.ptr(row);
        match self.kind {
            FieldKind::String => {
                let cs = self.charset;
                let mut value = prefix(cs, self.string_data(row), (self.field_length / cs.mbmaxlen) as usize);
                value = if cs.mbmaxlen == 1 {
                    &value[..value.iter().rposition(|&c| c != cs.pad_char).map_or(0, |i| i + 1)]
                } else {
                    &value[..cs.lengthsp(value)]
                };
                pack_string(to, value, self.length_bytes())
            }
            FieldKind::Varstring { length_bytes } => pack_string(to, self.string_data(row), length_bytes.into()),
            FieldKind::Bit { bit_len, .. } => {
                let odd = usize::from(bit_len > 0);
                if to.is_empty() {
                    return 0;
                }
                if odd > 0 {
                    to[0] = self.bit_odd_bits(row);
                }
                odd + put_key(&mut to[odd..], &ptr[..self.bytes_in_rec()])
            }
            _ if self.is_blob() => {
                let packlength = put_key(to, &ptr[..self.blob_packlength()]);
                packlength + put_key(&mut to[packlength..], self.blob_data(row))
            }
            _ => put_key(to, &ptr[..self.pack_length() as usize]),
        }
    }

    /// `unpack`: takes a value that was packed, by a server whose column has the type that `metadata` tells (0: the same); returns
    /// the number of its bytes.
    pub fn unpack(&self, thd: &mut Thd, row: &mut Record, from: &[u8], metadata: u32) -> usize {
        let at = self.offset as usize;
        let length = self.pack_length() as usize;
        match self.kind {
            FieldKind::String => {
                let size = if metadata != 0 {
                    ((metadata >> 4 & 0x300) ^ 0x300) + (metadata & 0xff)
                } else {
                    self.field_length
                };
                let length_bytes = if size > 255 { 2 } else { 1 };
                let value = varstring_at(from, length_bytes);
                let to = &mut row.buf[at..at + length];
                to[..value.len()].copy_from_slice(value);
                self.charset.fill(&mut to[value.len()..], self.charset.pad_char.into());
                length_bytes + value.len()
            }
            FieldKind::Varstring { length_bytes } => {
                let from_bytes = match metadata {
                    1..=255 if metadata < self.field_length => 1,
                    256.. if metadata < self.field_length => 2,
                    _ => length_bytes as usize,
                };
                let value = varstring_at(from, from_bytes);
                let own = length_bytes as usize;
                row.buf[at..at + own].copy_from_slice(&(value.len() as u16).to_le_bytes()[..own]);
                row.buf[at + own..at + own + value.len()].copy_from_slice(value);
                from_bytes + value.len()
            }
            FieldKind::NewDecimal { precision, .. } if metadata != 0 => {
                let (from_precision, from_dec) = (metadata >> 8 & 0xff, metadata & 0xff);
                let from_length = my_decimal_get_binary_size(from_precision, from_dec);
                let to = &mut row.buf[at..at + length];
                if from_length < length || from_precision < precision.into() || from_dec < self.dec.into() {
                    let mut value = MyDecimal::ZERO;
                    bin2decimal(from, &mut value, from_precision as i32, from_dec as i32, false);
                    decimal2bin(&value, to, precision.into(), self.dec.into());
                    from_length.min(length)
                } else {
                    to.copy_from_slice(&from[..length]);
                    length
                }
            }
            FieldKind::Bit { bit_len, .. } => {
                let (from_len, from_bits) = ((metadata >> 8 & 0xff) as usize, (metadata & 0xff) as u8);
                let whole = self.bytes_in_rec();
                if metadata == 0 || (from_bits == bit_len && from_len == whole) {
                    let odd = (bit_len > 0) as usize;
                    if odd > 0 {
                        self.bit_set_odd_bits(row, from[0]);
                    }
                    row.buf[at..at + whole].copy_from_slice(&from[odd..odd + whole]);
                    return odd + whole;
                }
                let n = from_len + (from_bits > 0) as usize;
                let mut value = from[..n].to_vec();
                if from_bits > 0 && from_len > 0 {
                    value[0] &= (1 << from_bits) - 1;
                }
                let _ = self.bit_store_str(thd, row, &value);
                n
            }
            _ if self.is_blob() => {
                let packlength = if metadata > 0 {
                    (metadata & 0xff) as usize
                } else {
                    self.blob_packlength()
                };
                let mut bytes = [0; 4];
                bytes[..packlength].copy_from_slice(&from[..packlength]);
                let end = packlength + u32::from_le_bytes(bytes) as usize;
                if matches!(self.kind, FieldKind::Blob { .. }) {
                    let _ = self.longstr_store(thd, row, &from[packlength..end], self.charset);
                } else {
                    self.set_blob_data(row, &from[packlength..end]);
                }
                end
            }
            _ => {
                row.buf[at..at + length].copy_from_slice(&from[..length]);
                length
            }
        }
    }
}

#[inline]
fn pack_string(to: &mut [u8], value: &[u8], length_bytes: usize) -> usize {
    let length = value.len().min(to.len().saturating_sub(length_bytes));
    let at = put_key(to, &(length as u16).to_le_bytes()[..length_bytes]);
    at + put_key(&mut to[at..], &value[..length])
}
