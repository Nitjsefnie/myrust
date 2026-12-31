// Copyright (c) 2023, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql-common/json_error_handler.h.

use mysys::my_time::MysqlTimeStatus;

/// Why a text is no JSON.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ParseError {
    pub message: &'static str,
    pub offset: usize,
    /// The document is nested too deeply: that is an error of its own, before the one about the text.
    pub too_deep: bool,
}

/// What a `JsonSerializationErrorHandler` or a `JsonErrorHandler` is told.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JsonError {
    KeyTooBig,
    ValueTooBig,
    TooDeep,
    /// `ER_INVALID_JSON_BINARY_DATA`
    InvalidBinary,
    /// `ER_INTERNAL_ERROR`
    Internal(&'static str),
    /// The text is longer than `max_allowed_packet`: a warning, and the value is NULL.
    PacketOverflow,
}

impl JsonError {
    /// The number of the error, for all but `Internal` one without arguments.
    pub fn code(self) -> u32 {
        match self {
            JsonError::KeyTooBig => errors::ER_JSON_KEY_TOO_BIG,
            JsonError::ValueTooBig => errors::ER_JSON_VALUE_TOO_BIG,
            JsonError::TooDeep => errors::ER_JSON_DOCUMENT_TOO_DEEP,
            JsonError::InvalidBinary => errors::ER_INVALID_JSON_BINARY_DATA,
            JsonError::Internal(_) => errors::ER_INTERNAL_ERROR,
            JsonError::PacketOverflow => errors::ER_WARN_ALLOWED_PACKET_OVERFLOWED,
        }
    }
}

/// What a `JsonCoercionHandler` is told: the type asked for, and `ER_INVALID_JSON_VALUE_FOR_CAST` or `ER_NUMERIC_JSON_VALUE_OUT_OF_RANGE`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CoerceError {
    pub target_type: &'static str,
    pub code: u32,
}

/// A JSON value as another type.
#[derive(Clone, Copy, Debug)]
pub struct Coerced<T> {
    /// The best that could be made of it, also after an error. `None`: nothing.
    pub value: Option<T>,
    pub error: Option<CoerceError>,
    /// How a date or time was read from a string, for the warnings about deprecated forms.
    pub status: Option<MysqlTimeStatus>,
}

impl<T> Coerced<T> {
    pub(crate) fn good(value: T) -> Coerced<T> {
        Coerced {
            value: Some(value),
            error: None,
            status: None,
        }
    }

    pub(crate) fn bad(value: Option<T>, target_type: &'static str, code: u32) -> Coerced<T> {
        Coerced {
            value,
            error: Some(CoerceError { target_type, code }),
            status: None,
        }
    }
}
