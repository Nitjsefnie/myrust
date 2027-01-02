// Copyright (c) 2015, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, plugin/x/src/ngs/mysqlx/getter_any.h, plugin/x/src/ngs/mysqlx/setter_any.h.

//! `Mysqlx.Datatypes.Any`: plain values taken out of it, and put into it.

use crate::messages::*;
use crate::xpl_error::{ER_X_INVALID_PROTOCOL_DATA, ErrorCode, Result};

fn invalid(message: &str) -> ErrorCode {
    ErrorCode::new(ER_X_INVALID_PROTOCOL_DATA, message)
}

/// A number of any type, as a cast in C++ makes another of it
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Number {
    Signed(i64),
    Unsigned(u64),
    Real(f64),
}

impl Number {
    pub fn as_i64(self) -> i64 {
        match self {
            Number::Signed(n) => n,
            Number::Unsigned(n) => n as i64,
            Number::Real(n) => n as i64,
        }
    }

    pub fn as_bool(self) -> bool {
        match self {
            Number::Signed(n) => n != 0,
            Number::Unsigned(n) => n != 0,
            Number::Real(n) => n != 0.0,
        }
    }
}

fn scalar_of(any: &Any) -> Result<&Scalar> {
    static UNSET: Scalar = Scalar {
        type_: ScalarType::VSint,
        v_signed_int: None,
        v_unsigned_int: None,
        v_octets: None,
        v_double: None,
        v_float: None,
        v_bool: None,
        v_string: None,
        has: 0,
    };
    match any.type_ {
        AnyType::Scalar => Ok(any.scalar.as_ref().unwrap_or(&UNSET)),
        _ => Err(invalid("Invalid data, expecting scalar")),
    }
}

/// `get_numeric_value`
pub fn get_numeric_value(any: &Any) -> Result<Number> {
    let scalar = scalar_of(any)?;
    Ok(match scalar.type_ {
        ScalarType::VBool => Number::Signed(scalar.v_bool.unwrap_or_default().into()),
        ScalarType::VDouble => Number::Real(scalar.v_double.unwrap_or_default()),
        ScalarType::VFloat => Number::Real(scalar.v_float.unwrap_or_default().into()),
        ScalarType::VSint => Number::Signed(scalar.v_signed_int.unwrap_or_default()),
        ScalarType::VUint => Number::Unsigned(scalar.v_unsigned_int.unwrap_or_default()),
        _ => return Err(invalid("Invalid data, expected numeric type")),
    })
}

/// `get_string_value`
pub fn get_string_value(any: &Any) -> Result<&[u8]> {
    let scalar = scalar_of(any)?;
    match scalar.type_ {
        ScalarType::VString => Ok(scalar.v_string.as_ref().map_or(b"", |s| &s.value)),
        ScalarType::VOctets => Ok(scalar.v_octets.as_ref().map_or(b"", |o| &o.value)),
        _ => Err(invalid("Invalid data, expected string type")),
    }
}

/// What `put_scalar_value_to_functor` calls its functor with
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ScalarValue<'a> {
    Null,
    Signed(i64),
    Unsigned(u64),
    Double(f64),
    Float(f32),
    Bool(bool),
    String(&'a [u8]),
    /// With its content type
    Octets(&'a [u8], u32),
}

pub fn scalar_value(any: &Any) -> Result<ScalarValue<'_>> {
    let scalar = scalar_of(any)?;
    let value = match scalar.type_ {
        ScalarType::VSint => scalar.v_signed_int.map(ScalarValue::Signed),
        ScalarType::VUint => scalar.v_unsigned_int.map(ScalarValue::Unsigned),
        ScalarType::VNull => Some(ScalarValue::Null),
        ScalarType::VOctets => scalar
            .v_octets
            .as_ref()
            .map(|o| ScalarValue::Octets(&o.value, o.content_type.unwrap_or_default())),
        ScalarType::VDouble => scalar.v_double.map(ScalarValue::Double),
        ScalarType::VFloat => scalar.v_float.map(ScalarValue::Float),
        ScalarType::VBool => scalar.v_bool.map(ScalarValue::Bool),
        ScalarType::VString => scalar.v_string.as_ref().map(|s| ScalarValue::String(&s.value)),
    };
    value.ok_or_else(|| {
        let number = scalar.type_ as u32;
        invalid(&format!("Missing field required for ScalarType: {number}"))
    })
}

// `Setter_any`

pub fn string_scalar(value: &[u8]) -> Scalar {
    Scalar {
        type_: ScalarType::VString,
        v_string: Some(ScalarString {
            value: value.to_vec(),
            ..Default::default()
        }),
        ..Default::default()
    }
}

pub fn any_scalar(scalar: Scalar) -> Any {
    Any {
        type_: AnyType::Scalar,
        scalar: Some(scalar),
        ..Default::default()
    }
}

pub fn any_bool(value: bool) -> Any {
    any_scalar(Scalar {
        type_: ScalarType::VBool,
        v_bool: Some(value),
        ..Default::default()
    })
}

pub fn any_array<'a>(values: impl IntoIterator<Item = &'a str>) -> Any {
    let values = values.into_iter();
    Any {
        type_: AnyType::Array,
        array: Some(Array {
            value: values.map(|v| any_scalar(string_scalar(v.as_bytes()))).collect(),
            ..Default::default()
        }),
        ..Default::default()
    }
}

pub fn any_object(fields: Vec<(&str, Any)>) -> Any {
    let field = |(key, value): (&str, Any)| ObjectField {
        key: key.as_bytes().to_vec(),
        value,
        ..Default::default()
    };
    Any {
        type_: AnyType::Object,
        obj: Some(Object {
            fld: fields.into_iter().map(field).collect(),
            ..Default::default()
        }),
        ..Default::default()
    }
}
