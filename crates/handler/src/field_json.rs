// Copyright (c) 2015, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/field.cc (Field_json), sql-common/json_error_handler.cc, sql/item_json_func.cc (ensure_utf8mb4,
// save_json_to_field).

//! The JSON column, and what a session is told of JSON values.

use crate::*;
use errors::Arg;
use json::{Coerced, JsonError, JsonRef, ParseError, Scalar, Value, parse_binary};
use mysys::my_time::MyTimeFlags;
use mysys::{DateVal, DatetimeVal, MyDecimal, TimeVal};
use session::sql_time::{check_deprecated_datetime_format, datetime_conversion_flags};
use session::{CheckFields, Reported, Severity, Thd};
use strings::{CharsetInfo, SqlString, my_charset_bin, my_charset_utf8mb4_bin};

type Status = TypeConversionStatus;

/// `JsonSerializationDefaultErrorHandler`
#[cold]
pub fn json_error(thd: &mut Thd, e: JsonError) -> Reported {
    match e {
        JsonError::Internal(message) => thd.my_error(e.code(), &[message.into()]),
        JsonError::PacketOverflow => json_overflow(thd),
        _ => thd.my_error(e.code(), &[]),
    }
}

/// A document that is longer than `max_allowed_packet`.
#[cold]
fn json_overflow(thd: &mut Thd) -> Reported {
    let max = thd.variables.max_allowed_packet;
    let args = ["json_binary::serialize".into(), max.into()];
    thd.my_error(errors::ER_WARN_ALLOWED_PACKET_OVERFLOWED, &args)
}

/// `JsonDepthErrorHandler`, before what is said of the text itself.
pub fn json_too_deep(thd: &mut Thd, e: &ParseError) {
    if e.too_deep {
        let _ = thd.my_error(errors::ER_JSON_DOCUMENT_TOO_DEEP, &[]);
    }
}

/// `JsonCoercionWarnHandler` with the name of the column or function, and the warnings about how a date or time was written. `None`: there
/// is no such value.
pub fn json_coerced<T>(thd: &mut Thd, coerced: Coerced<T>, name: &[u8]) -> Option<T> {
    if let Some(e) = coerced.error {
        let args = coercion_args(thd, e.target_type, name);
        thd.push_warning(Severity::Warning, e.code, &args);
    } else if let Some(mut status) = coerced.status {
        check_deprecated_datetime_format(thd, my_charset_utf8mb4_bin, &mut status);
    }
    coerced.value
}

fn coercion_args<'a>(thd: &mut Thd, target_type: &'a str, name: &'a [u8]) -> [Arg<'a>; 4] {
    let row = thd.da().current_row_for_condition;
    [target_type.into(), "".into(), name.into(), row.into()]
}

/// `Json_wrapper::to_string`. A text that is too long is NULL with a warning, which names the function.
pub fn json_to_string(
    thd: &mut Thd,
    value: JsonRef,
    json_quoted: bool,
    func_name: &[u8],
    out: &mut SqlString,
) -> Result<Option<()>, Reported> {
    let max = thd.variables.max_allowed_packet as usize;
    let written = value.to_string(out.clear(), json_quoted, max);
    json_written(thd, written, func_name, out)
}

/// What writing a text came to, for `json_to_string` and the pretty form.
pub fn json_written(
    thd: &mut Thd,
    written: Result<(), JsonError>,
    func_name: &[u8],
    out: &mut SqlString,
) -> Result<Option<()>, Reported> {
    out.set_charset(my_charset_utf8mb4_bin);
    match written {
        Ok(()) => Ok(Some(())),
        Err(JsonError::PacketOverflow) => {
            let max = thd.variables.max_allowed_packet;
            let args = [func_name.into(), max.into()];
            thd.push_warning(Severity::Warning, errors::ER_WARN_ALLOWED_PACKET_OVERFLOWED, &args);
            thd.check_error()?;
            Ok(None)
        }
        Err(e) => Err(json_error(thd, e)),
    }
}

/// `ensure_utf8mb4`: the text in utf8mb4, in `buf` if it had to be converted. `Ok(None)`: it is binary, which is an error where `require_string`.
pub fn ensure_utf8mb4<'a>(
    thd: &mut Thd,
    text: &'a [u8],
    cs: &CharsetInfo,
    buf: &'a mut Vec<u8>,
    require_string: bool,
) -> Result<Option<&'a [u8]>, Reported> {
    if std::ptr::eq(cs, my_charset_bin) {
        if require_string {
            return Err(thd.my_error(errors::ER_INVALID_JSON_CHARSET, &["binary".into()]));
        }
        return Ok(None);
    }
    if matches!(cs.csname, "utf8mb4" | "utf8mb3" | "ascii") {
        return Ok(Some(text));
    }
    let mut converted = SqlString::default();
    converted.copy_converted(text, cs, my_charset_utf8mb4_bin);
    *buf = converted.into_vec();
    Ok(Some(buf))
}

impl Field {
    /// `table.column`
    fn json_name(&self) -> String {
        format!("{}.{}", self.table_name, self.field_name)
    }

    /// `Field_json::store(const char *, …)`: a text that is parsed.
    pub(crate) fn json_store_str(&self, thd: &mut Thd, row: &mut Record, from: &[u8], cs: &CharsetInfo) -> Status {
        self.set_blob_data(row, b"");
        let mut buf = Vec::new();
        let Ok(Some(text)) = ensure_utf8mb4(thd, from, cs, &mut buf, true) else {
            return Status::ErrBadValue;
        };
        match json::parse(text) {
            Ok(dom) => self.store_json(thd, row, JsonRef::Dom(&dom)),
            Err(e) => {
                json_too_deep(thd, &e);
                let column = self.json_name();
                let args = [e.message.into(), (e.offset as u32).into(), (&column).into()];
                let _ = thd.my_error(errors::ER_INVALID_JSON_TEXT, &args);
                Status::ErrBadValue
            }
        }
    }

    /// `Field_json::store_json`
    pub fn store_json(&self, thd: &mut Thd, row: &mut Record, value: JsonRef) -> Status {
        // The memory of the last row's value is used again.
        let mut data = std::mem::take(&mut row.blobs[self.blob_index as usize]);
        let mut stored = Status::Ok;
        if let Err(e) = value.to_binary(&mut data) {
            let _ = json_error(thd, e);
            stored = Status::ErrBadValue;
        } else if data.len() > thd.variables.max_allowed_packet as usize {
            let _ = json_overflow(thd);
            stored = Status::ErrBadValue;
        }
        if stored != Status::Ok {
            data.clear();
        }
        self.store_blob_length(row, data.len());
        row.blobs[self.blob_index as usize] = data;
        stored
    }

    /// `Field_json::store_binary`: a document in its binary form.
    pub fn store_json_binary(&self, thd: &mut Thd, row: &mut Record, data: &[u8]) -> Status {
        if data.len() > thd.variables.max_allowed_packet as usize {
            let _ = json_overflow(thd);
            return Status::ErrBadValue;
        }
        self.set_blob_data(row, data);
        Status::Ok
    }

    /// `Field_json::val_json`
    pub fn val_json<'r>(&self, thd: &mut Thd, row: &'r Record) -> Result<Value<'r>, Reported> {
        match parse_binary(self.blob_data(row)) {
            Value::Error => Err(json_error(thd, JsonError::InvalidBinary)),
            value => Ok(value),
        }
    }

    /// The value for what no error can be reported of: broken JSON counts as such.
    pub(crate) fn json_ref<'r>(&self, row: &'r Record) -> JsonRef<'r> {
        JsonRef::Binary(parse_binary(self.blob_data(row)))
    }

    pub(crate) fn json_val_int(&self, thd: &mut Thd, row: &Record) -> Result<i64, Reported> {
        let (value, _) = JsonRef::Binary(self.val_json(thd, row)?).coerce_int();
        let value = json_coerced(thd, value, self.field_name.as_bytes());
        thd.check_error()?;
        Ok(value.unwrap_or(0))
    }

    pub(crate) fn json_val_real(&self, thd: &mut Thd, row: &Record) -> Result<f64, Reported> {
        let value = JsonRef::Binary(self.val_json(thd, row)?).coerce_real();
        let value = json_coerced(thd, value, self.field_name.as_bytes());
        thd.check_error()?;
        Ok(value.unwrap_or(0.0))
    }

    pub(crate) fn json_val_decimal(&self, thd: &mut Thd, row: &Record) -> Result<MyDecimal, Reported> {
        let value = JsonRef::Binary(self.val_json(thd, row)?).coerce_decimal();
        let value = json_coerced(thd, value, self.field_name.as_bytes());
        thd.check_error()?;
        Ok(value.unwrap_or_default())
    }

    pub(crate) fn json_val_str(&self, thd: &mut Thd, row: &Record, buf: &mut SqlString) -> Result<(), Reported> {
        let value = JsonRef::Binary(self.val_json(thd, row)?);
        if json_to_string(thd, value, true, self.field_name.as_bytes(), buf)?.is_none() {
            buf.clear();
        }
        Ok(())
    }

    pub(crate) fn json_val_date(
        &self,
        thd: &mut Thd,
        row: &Record,
        flags: MyTimeFlags,
    ) -> Result<Option<DateVal>, Reported> {
        let value = JsonRef::Binary(self.val_json(thd, row)?).coerce_date(flags);
        let value = json_coerced(thd, value, self.field_name.as_bytes());
        thd.check_error()?;
        Ok(value)
    }

    pub(crate) fn json_val_datetime(
        &self,
        thd: &mut Thd,
        row: &Record,
        flags: MyTimeFlags,
    ) -> Result<Option<DatetimeVal>, Reported> {
        let value = JsonRef::Binary(self.val_json(thd, row)?).coerce_datetime(flags);
        let value = json_coerced(thd, value, self.field_name.as_bytes());
        thd.check_error()?;
        Ok(value)
    }

    pub(crate) fn json_val_time(&self, thd: &mut Thd, row: &Record) -> Result<Option<TimeVal>, Reported> {
        let value = JsonRef::Binary(self.val_json(thd, row)?).coerce_time();
        let value = json_coerced(thd, value, self.field_name.as_bytes());
        thd.check_error()?;
        Ok(value)
    }

    /// `save_json_to_field`: stores a JSON value in a column of any type, for `JSON_TABLE` and multi-valued keys. `false`: it cannot be; then
    /// an error has been reported, unless `no_error`.
    pub fn store_from_json(&self, thd: &mut Thd, row: &mut Record, value: JsonRef, no_error: bool) -> bool {
        self.set_notnull(row);
        if matches!(self.kind, FieldKind::Json) {
            return self.store_json(thd, row, value) == Status::Ok;
        }
        let name = self.field_name.as_bytes();
        if !value.is_scalar() {
            if !no_error {
                let _ = thd.my_error(errors::ER_WRONG_JSON_TABLE_VALUE, &[name.into()]);
            }
            return false;
        }
        let saved = std::mem::replace(
            &mut thd.check_for_truncated_fields,
            if no_error {
                CheckFields::Ignore
            } else {
                CheckFields::ErrorForNull
            },
        );
        let stored = self.store_scalar_of_json(thd, row, value, no_error);
        thd.check_for_truncated_fields = saved;
        if !stored && !no_error {
            let _ = thd.my_error(errors::ER_JT_VALUE_OUT_OF_RANGE, &[name.into()]);
        }
        stored
    }

    fn store_scalar_of_json(&self, thd: &mut Thd, row: &mut Record, value: JsonRef, no_error: bool) -> bool {
        /// The value, after the handler was told of what is wrong with it.
        fn told<T>(field: &Field, thd: &mut Thd, coerced: Coerced<T>, no_error: bool) -> Option<T> {
            let name = field.field_name.as_bytes();
            match coerced.error {
                Some(e) if !no_error => {
                    let args = coercion_args(thd, e.target_type, name);
                    let _ = thd.my_error(e.code, &args);
                    None
                }
                Some(_) => {
                    json_coerced(thd, coerced, name);
                    None
                }
                None => json_coerced(thd, coerced, name),
            }
        }
        let status = match (self.result_type(), value.scalar()) {
            (ItemResult::Int, scalar) => {
                let Some(v) = told(self, thd, value.coerce_int().0, no_error) else {
                    return false;
                };
                let unsigned = match scalar {
                    Scalar::Int(_) => false,
                    Scalar::Uint(_) => true,
                    _ => self.is_unsigned(),
                };
                self.store_int(thd, row, v, unsigned)
            }
            (ItemResult::Real, _) => match told(self, thd, value.coerce_real(), no_error) {
                Some(v) => self.store_real(thd, row, v),
                None => return false,
            },
            (ItemResult::Decimal, _) => match told(self, thd, value.coerce_decimal(), no_error) {
                Some(v) => self.store_decimal(thd, row, &v),
                None => return false,
            },
            (_, Scalar::Time(v)) if self.field_type() == FieldType::Time => {
                return self.store_time(thd, row, v, 6) == Status::Ok;
            }
            (_, Scalar::Date(v)) if self.field_type() == FieldType::Date => {
                return self.store_date(thd, row, v) == Status::Ok;
            }
            (_, Scalar::Datetime(_)) if matches!(self.field_type(), FieldType::Datetime | FieldType::Timestamp) => {
                let flags = datetime_conversion_flags(thd);
                return match told(self, thd, value.coerce_datetime(flags), no_error) {
                    Some(v) => self.store_datetime(thd, row, &v, 6) == Status::Ok,
                    None => false,
                };
            }
            // `can_store_json_value_unencoded`
            (_, Scalar::Opaque(json::field_type::STRING | json::field_type::VARCHAR, bytes))
                if matches!(
                    self.field_type(),
                    FieldType::Varchar | FieldType::Blob | FieldType::String
                ) =>
            {
                self.store_str(thd, row, bytes, self.charset)
            }
            _ => {
                let mut text = Buf::new();
                if !matches!(
                    json_to_string(thd, value, false, b"JSON_TABLE", &mut text),
                    Ok(Some(()))
                ) {
                    return false;
                }
                self.store_str(thd, row, text.as_bytes(), my_charset_utf8mb4_bin)
            }
        };
        status < Status::WarnOutOfRange
    }
}
