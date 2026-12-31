// Copyright (c) 2015, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql-common/json_dom.h (Json_wrapper), sql-common/json_dom.cc.

//! What can be done with a JSON value whichever form it has.

use crate::error::Coerced;
use crate::json_binary::*;
use crate::json_dom::{Members, field_type, path_gives_duplicates};
use crate::json_hash::{CrcHasher, Hasher};
use crate::json_parse::JSON_DOCUMENT_MAX_DEPTH;
use crate::json_path::PathLeg;
use crate::{JsonDom, JsonError};
use errors::{ER_INVALID_JSON_VALUE_FOR_CAST, ER_NUMERIC_JSON_VALUE_OUT_OF_RANGE};
use mysys::base64::base64_encode;
use mysys::decimal::*;
use mysys::dtoa::{GcvtArg, MY_GCVT_MAX_FIELD_WIDTH, my_gcvt};
use mysys::my_decimal::*;
use mysys::my_strtoll10::{MY_ERRNO_ERANGE, my_strtoll10};
use mysys::my_time::*;
use mysys::{DateVal, TimeVal};
use std::cmp::Ordering;
use std::sync::Arc;
use strings::{CharsetInfo, my_charset_bin, my_charset_utf8mb4_bin};

/// `enum_json_type`, in the order in which values of different types are ordered.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum JsonType {
    Null,
    Decimal,
    Int,
    Uint,
    Double,
    String,
    Object,
    Array,
    Boolean,
    Date,
    Time,
    Datetime,
    Timestamp,
    Opaque,
    Error,
}

/// A value, or a view of a part of one.
#[derive(Clone, Copy, Debug)]
pub enum JsonRef<'a> {
    Dom(&'a JsonDom),
    Binary(Value<'a>),
}

/// The value of a `JsonRef` that is no container, read.
#[derive(Clone, Copy, Debug)]
pub enum Scalar<'a> {
    Null,
    Boolean(bool),
    Int(i64),
    Uint(u64),
    Double(f64),
    Decimal(MyDecimal),
    String(&'a [u8]),
    Date(DateVal),
    Time(TimeVal),
    Datetime(i64),
    Timestamp(i64),
    Opaque(u8, &'a [u8]),
    Object,
    Array,
    Error,
}

impl Scalar<'_> {
    /// `None` for a container and for what is no JSON.
    pub fn to_dom(self) -> Option<JsonDom> {
        Some(match self {
            Scalar::Null => JsonDom::Null,
            Scalar::Boolean(v) => JsonDom::Boolean(v),
            Scalar::Int(v) => JsonDom::Int(v),
            Scalar::Uint(v) => JsonDom::Uint(v),
            Scalar::Double(v) => JsonDom::Double(v),
            Scalar::Decimal(v) => JsonDom::Decimal(Box::new(v)),
            Scalar::String(v) => JsonDom::String(v.into()),
            Scalar::Date(v) => JsonDom::Date(v),
            Scalar::Time(v) => JsonDom::Time(v),
            Scalar::Datetime(v) => JsonDom::Datetime(v),
            Scalar::Timestamp(v) => JsonDom::Timestamp(v),
            Scalar::Opaque(tp, v) => JsonDom::Opaque(tp, v.into()),
            Scalar::Object | Scalar::Array | Scalar::Error => return None,
        })
    }
}

/// `Json_wrapper`: a value, its own or another's.
#[derive(Clone, Debug)]
pub enum JsonWrapper<'a> {
    Ref(JsonRef<'a>),
    Owned(JsonDom),
    /// One that is kept from row to row.
    Shared(Arc<JsonDom>),
}

impl From<JsonDom> for JsonWrapper<'_> {
    fn from(dom: JsonDom) -> Self {
        JsonWrapper::Owned(dom)
    }
}

impl<'a> From<JsonRef<'a>> for JsonWrapper<'a> {
    fn from(r: JsonRef<'a>) -> Self {
        JsonWrapper::Ref(r)
    }
}

impl<'a> From<Value<'a>> for JsonWrapper<'a> {
    fn from(v: Value<'a>) -> Self {
        JsonWrapper::Ref(JsonRef::Binary(v))
    }
}

impl<'a> JsonWrapper<'a> {
    pub fn get(&self) -> JsonRef<'_> {
        match self {
            JsonWrapper::Ref(r) => *r,
            JsonWrapper::Owned(dom) => JsonRef::Dom(dom),
            JsonWrapper::Shared(dom) => JsonRef::Dom(dom),
        }
    }

    /// `to_dom`, `clone_dom`: the value as a tree of the caller's own. `None`: it is no JSON.
    pub fn into_dom(self) -> Option<JsonDom> {
        match self {
            JsonWrapper::Owned(dom) => Some(dom),
            JsonWrapper::Shared(dom) => Some(Arc::try_unwrap(dom).unwrap_or_else(|dom| (*dom).clone())),
            JsonWrapper::Ref(r) => r.to_dom(),
        }
    }

    /// `seek`: what the path leads to. `None`: the value is no JSON.
    pub fn seek<'s>(&'s mut self, legs: &[PathLeg], auto_wrap: bool, only_need_one: bool) -> Option<Vec<JsonRef<'s>>> {
        if let JsonWrapper::Ref(JsonRef::Binary(value)) = self {
            if !path_gives_duplicates(legs, auto_wrap) {
                let hits = value.seek_no_dup_elimination(legs, auto_wrap, only_need_one);
                return Some(hits.into_iter().map(JsonRef::Binary).collect());
            }
            *self = JsonWrapper::Owned(JsonDom::from_binary(*value)?);
        }
        let JsonRef::Dom(dom) = self.get() else {
            unreachable!("it has been made a tree");
        };
        let hits = dom.seek(legs, auto_wrap, only_need_one);
        Some(hits.into_iter().map(JsonRef::Dom).collect())
    }

    /// The value without a connection to where it was read from.
    pub fn into_owned(self) -> Option<JsonWrapper<'static>> {
        Some(match self {
            JsonWrapper::Shared(dom) => JsonWrapper::Shared(dom),
            other => JsonWrapper::Owned(other.into_dom()?),
        })
    }
}

impl<'a> Value<'a> {
    /// The value that a path without wildcards leads to.
    pub fn seek_one(self, legs: &[PathLeg]) -> Option<Value<'a>> {
        self.seek_no_dup_elimination(legs, true, true).pop()
    }

    /// `Json_wrapper::seek` on the binary form, for a path that leads to no value twice.
    pub(crate) fn seek_no_dup_elimination(
        self,
        legs: &[PathLeg],
        auto_wrap: bool,
        only_need_one: bool,
    ) -> Vec<Value<'a>> {
        let mut hits = Vec::new();
        self.seek(legs, auto_wrap, only_need_one, &mut hits);
        hits
    }

    /// Answers whether the search is over.
    fn seek(self, legs: &[PathLeg], auto_wrap: bool, only_need_one: bool, hits: &mut Vec<Value<'a>>) -> bool {
        let Some((leg, next)) = legs.split_first() else {
            hits.push(self);
            return only_need_one;
        };
        match (leg, self) {
            (PathLeg::Member(name), Value::Container(c)) if c.is_object => c
                .lookup_index(name)
                .is_some_and(|i| c.element(i).seek(next, auto_wrap, only_need_one, hits)),
            (PathLeg::MemberWildcard, Value::Container(c)) if c.is_object => {
                (0..c.count).any(|i| c.element(i).seek(next, auto_wrap, only_need_one, hits))
            }
            (PathLeg::ArrayCell(index), Value::Container(c)) if !c.is_object => {
                let index = index.position(c.count);
                index.within_bounds && c.element(index.position).seek(next, auto_wrap, only_need_one, hits)
            }
            (PathLeg::ArrayRange(..) | PathLeg::ArrayCellWildcard, Value::Container(c)) if !c.is_object => leg
                .array_range(c.count)
                .any(|i| c.element(i).seek(next, auto_wrap, only_need_one, hits)),
            (PathLeg::Ellipsis, value) => {
                value.for_each_node(&mut |child| child.seek(next, auto_wrap, only_need_one, hits))
            }
            (leg, value) if auto_wrap && leg.is_autowrap() => value.seek(next, auto_wrap, only_need_one, hits),
            _ => false,
        }
    }
}

/// The members of an object, in their order.
#[derive(Clone)]
pub enum ObjectMembers<'a> {
    Dom(Members<'a>),
    Binary(Container<'a>, usize),
    None,
}

impl<'a> Iterator for ObjectMembers<'a> {
    type Item = (&'a [u8], JsonRef<'a>);
    fn next(&mut self) -> Option<Self::Item> {
        match self {
            ObjectMembers::Dom(members) => members.next().map(|(k, v)| (k, JsonRef::Dom(v))),
            ObjectMembers::Binary(c, i) => {
                if *i == c.count {
                    return None;
                }
                *i += 1;
                let key = c.key(*i - 1).unwrap_or(b"");
                Some((key, JsonRef::Binary(c.element(*i - 1))))
            }
            ObjectMembers::None => None,
        }
    }
}

fn append_comma(buf: &mut Vec<u8>, pretty: bool) {
    buf.extend(if pretty { &b","[..] } else { b", " });
}

fn newline_and_indent(buf: &mut Vec<u8>, level: usize) {
    buf.push(b'\n');
    buf.resize(buf.len() + level * 2, b' ');
}

/// `double_quote`: a string as JSON text.
pub fn double_quote(text: &[u8], buf: &mut Vec<u8>) {
    buf.reserve(text.len() + 2);
    buf.push(b'"');
    let mut plain = 0;
    for (i, &c) in text.iter().enumerate() {
        if c > 0x1F && c != b'"' && c != b'\\' {
            continue;
        }
        buf.extend(&text[plain..i]);
        plain = i + 1;
        buf.push(b'\\');
        match c {
            8 => buf.push(b'b'),
            b'\t' => buf.push(b't'),
            b'\n' => buf.push(b'n'),
            12 => buf.push(b'f'),
            b'\r' => buf.push(b'r'),
            b'"' | b'\\' => buf.push(c),
            _ => {
                let digit = |d: u8| b"0123456789abcdef"[d as usize];
                buf.extend([b'u', b'0', b'0', digit(c >> 4), digit(c & 15)]);
            }
        }
    }
    buf.extend(&text[plain..]);
    buf.push(b'"');
}

impl<'a> JsonRef<'a> {
    /// `type`
    pub fn json_type(self) -> JsonType {
        match self {
            JsonRef::Dom(dom) => match dom {
                JsonDom::Null => JsonType::Null,
                JsonDom::Boolean(_) => JsonType::Boolean,
                JsonDom::Int(_) => JsonType::Int,
                JsonDom::Uint(_) => JsonType::Uint,
                JsonDom::Double(_) => JsonType::Double,
                JsonDom::Decimal(_) => JsonType::Decimal,
                JsonDom::String(_) => JsonType::String,
                JsonDom::Object(_) => JsonType::Object,
                JsonDom::Array(_) => JsonType::Array,
                JsonDom::Date(_) => JsonType::Date,
                JsonDom::Time(_) => JsonType::Time,
                JsonDom::Datetime(_) => JsonType::Datetime,
                JsonDom::Timestamp(_) => JsonType::Timestamp,
                JsonDom::Opaque(..) => JsonType::Opaque,
            },
            JsonRef::Binary(value) => match value {
                Value::Null => JsonType::Null,
                Value::Bool(_) => JsonType::Boolean,
                Value::Int(_) => JsonType::Int,
                Value::Uint(_) => JsonType::Uint,
                Value::Double(_) => JsonType::Double,
                Value::String(_) => JsonType::String,
                Value::Container(c) if c.is_object => JsonType::Object,
                Value::Container(_) => JsonType::Array,
                Value::Opaque(tp, _) => match tp {
                    field_type::NEWDECIMAL => JsonType::Decimal,
                    field_type::DATETIME => JsonType::Datetime,
                    field_type::TIMESTAMP => JsonType::Timestamp,
                    field_type::DATE => JsonType::Date,
                    field_type::TIME => JsonType::Time,
                    _ => JsonType::Opaque,
                },
                Value::Error => JsonType::Error,
            },
        }
    }

    /// `json_type_name`: as `JSON_TYPE` names it.
    pub fn type_name(self) -> &'static str {
        const NAMES: [&str; 15] = [
            "NULL",
            "DECIMAL",
            "INTEGER",
            "UNSIGNED INTEGER",
            "DOUBLE",
            "STRING",
            "OBJECT",
            "ARRAY",
            "BOOLEAN",
            "DATE",
            "TIME",
            "DATETIME",
            "TIMESTAMP",
            "OPAQUE",
            "ERROR",
        ];
        match self.scalar() {
            Scalar::Opaque(field_type::VARCHAR | field_type::TINY_BLOB..=field_type::STRING, _) => "BLOB",
            Scalar::Opaque(field_type::BIT, _) => "BIT",
            _ => NAMES[self.json_type() as usize],
        }
    }

    pub fn is_array(self) -> bool {
        self.json_type() == JsonType::Array
    }

    pub fn is_scalar(self) -> bool {
        !matches!(self.json_type(), JsonType::Array | JsonType::Object)
    }

    pub fn scalar(self) -> Scalar<'a> {
        match self {
            JsonRef::Dom(dom) => match dom {
                JsonDom::Null => Scalar::Null,
                JsonDom::Boolean(v) => Scalar::Boolean(*v),
                JsonDom::Int(v) => Scalar::Int(*v),
                JsonDom::Uint(v) => Scalar::Uint(*v),
                JsonDom::Double(v) => Scalar::Double(*v),
                JsonDom::Decimal(v) => Scalar::Decimal(**v),
                JsonDom::String(v) => Scalar::String(v),
                JsonDom::Object(_) => Scalar::Object,
                JsonDom::Array(_) => Scalar::Array,
                JsonDom::Date(v) => Scalar::Date(*v),
                JsonDom::Time(v) => Scalar::Time(*v),
                JsonDom::Datetime(v) => Scalar::Datetime(*v),
                JsonDom::Timestamp(v) => Scalar::Timestamp(*v),
                JsonDom::Opaque(tp, v) => Scalar::Opaque(*tp, v),
            },
            JsonRef::Binary(value) => match value {
                Value::Null => Scalar::Null,
                Value::Bool(v) => Scalar::Boolean(v),
                Value::Int(v) => Scalar::Int(v),
                Value::Uint(v) => Scalar::Uint(v),
                Value::Double(v) => Scalar::Double(v),
                Value::String(v) => Scalar::String(v),
                Value::Container(c) if c.is_object => Scalar::Object,
                Value::Container(_) => Scalar::Array,
                Value::Error => Scalar::Error,
                Value::Opaque(field_type::NEWDECIMAL, v) => {
                    decimal_from_binary(v).map_or(Scalar::Error, Scalar::Decimal)
                }
                Value::Opaque(tp, v) => {
                    let packed = v.first_chunk().map(|v| i64::from_le_bytes(*v));
                    match (tp, packed) {
                        (field_type::DATE, Some(v)) => Scalar::Date(date_from_json_storage(v)),
                        (field_type::TIME, Some(v)) => Scalar::Time(time_from_json_storage(v)),
                        (field_type::DATETIME, Some(v)) => Scalar::Datetime(v),
                        (field_type::TIMESTAMP, Some(v)) => Scalar::Timestamp(v),
                        (field_type::DATE..=field_type::DATETIME | field_type::TIMESTAMP, None) => Scalar::Error,
                        _ => Scalar::Opaque(tp, v),
                    }
                }
            },
        }
    }

    /// `clone_dom`: `None`: it is no JSON.
    pub fn to_dom(self) -> Option<JsonDom> {
        match self {
            JsonRef::Dom(dom) => Some(dom.clone()),
            JsonRef::Binary(value) => JsonDom::from_binary(value),
        }
    }

    /// `to_binary`
    pub fn to_binary(self, buf: &mut Vec<u8>) -> Result<(), JsonError> {
        match self {
            JsonRef::Dom(dom) => serialize(dom, buf),
            JsonRef::Binary(value) => value.raw_binary(buf),
        }
    }

    /// `length`: of a scalar 1.
    pub fn length(self) -> usize {
        match self {
            JsonRef::Dom(JsonDom::Array(array)) => array.len(),
            JsonRef::Dom(JsonDom::Object(object)) => object.len(),
            JsonRef::Binary(Value::Container(c)) => c.count,
            _ => 1,
        }
    }

    /// `operator[]`: what is no array is its own only element.
    pub fn at(self, index: usize) -> JsonRef<'a> {
        match self {
            JsonRef::Dom(JsonDom::Array(array)) => JsonRef::Dom(&array[index]),
            JsonRef::Binary(Value::Container(c)) if !c.is_object => JsonRef::Binary(c.element(index)),
            _ => self,
        }
    }

    /// `lookup`
    pub fn lookup(self, key: &[u8]) -> Option<JsonRef<'a>> {
        match self {
            JsonRef::Dom(JsonDom::Object(object)) => object.get(key).map(JsonRef::Dom),
            JsonRef::Binary(Value::Container(c)) if c.is_object => {
                c.lookup_index(key).map(|i| JsonRef::Binary(c.element(i)))
            }
            _ => None,
        }
    }

    /// `Json_object_wrapper`
    pub fn members(self) -> ObjectMembers<'a> {
        match self {
            JsonRef::Dom(JsonDom::Object(object)) => ObjectMembers::Dom(object.members()),
            JsonRef::Binary(Value::Container(c)) if c.is_object => ObjectMembers::Binary(c, 0),
            _ => ObjectMembers::None,
        }
    }

    /// `depth`
    pub fn depth(self) -> usize {
        let children = match self.json_type() {
            JsonType::Array => (0..self.length()).map(|i| self.at(i).depth()).max(),
            JsonType::Object => self.members().map(|m| m.1.depth()).max(),
            _ => return 1,
        };
        1 + children.unwrap_or(0)
    }

    /// `to_string`: appends the text, in utf8mb4; a string at the top without quotes unless `json_quoted`. `max` is `max_allowed_packet`.
    pub fn to_string(self, buf: &mut Vec<u8>, json_quoted: bool, max: usize) -> Result<(), JsonError> {
        self.write(buf, json_quoted, false, 0, max)
    }

    /// `to_pretty_string`
    pub fn to_pretty_string(self, buf: &mut Vec<u8>, max: usize) -> Result<(), JsonError> {
        self.write(buf, true, true, 0, max)
    }

    /// `wrapper_to_string`
    fn write(
        self,
        buf: &mut Vec<u8>,
        json_quoted: bool,
        pretty: bool,
        mut depth: usize,
        max: usize,
    ) -> Result<(), JsonError> {
        let quote = |buf: &mut Vec<u8>, text: &[u8]| {
            let quotes = &b"\""[..json_quoted as usize];
            buf.extend(quotes);
            buf.extend(text);
            buf.extend(quotes);
        };
        let mut text = [0; 128];
        match self.scalar() {
            Scalar::Null => buf.extend(b"null"),
            Scalar::Boolean(v) => buf.extend(if v { &b"true"[..] } else { b"false" }),
            Scalar::Int(v) => {
                let length = mysys::int2str::longlong10_to_str(v, &mut text, false);
                buf.extend(&text[..length]);
            }
            Scalar::Uint(v) => {
                let length = mysys::int2str::longlong10_to_str(v as i64, &mut text, true);
                buf.extend(&text[..length]);
            }
            Scalar::Double(v) => {
                let (length, _) = my_gcvt(v, GcvtArg::Double, MY_GCVT_MAX_FIELD_WIDTH, &mut text);
                let text = &text[..length];
                buf.extend(text);
                if !text.iter().any(|c| matches!(c, b'.' | b'e')) {
                    buf.extend(b".0");
                }
            }
            Scalar::Decimal(v) => {
                let (error, length) = decimal2string(&v, &mut text, 0, 0);
                if error != E_DEC_OK {
                    return Err(JsonError::InvalidBinary);
                }
                buf.extend(&text[..length]);
            }
            Scalar::String(v) | Scalar::Opaque(field_type::VAR_STRING, v) => {
                if json_quoted {
                    double_quote(v, buf);
                } else {
                    buf.extend(v);
                }
            }
            Scalar::Time(v) => {
                let length = v.to_string(&mut text, 6);
                quote(buf, &text[..length]);
            }
            Scalar::Date(v) => {
                let length = v.to_string(&mut text);
                quote(buf, &text[..length]);
            }
            Scalar::Datetime(v) | Scalar::Timestamp(v) => {
                let length = my_datetime_to_str(&TIME_from_longlong_datetime_packed(v), &mut text, 6);
                quote(buf, &text[..length]);
            }
            Scalar::Opaque(tp, v) => {
                let mut encoded = format!("base64:type{tp}:").into_bytes();
                base64_encode(v, &mut encoded);
                if json_quoted {
                    double_quote(&encoded, buf);
                } else {
                    buf.extend(&encoded);
                }
            }
            kind @ (Scalar::Array | Scalar::Object) => {
                depth += 1;
                if depth > JSON_DOCUMENT_MAX_DEPTH {
                    return Err(JsonError::TooDeep);
                }
                let is_array = matches!(kind, Scalar::Array);
                buf.push(if is_array { b'[' } else { b'{' });
                let mut members = self.members();
                let count = self.length();
                for i in 0..count {
                    if i > 0 {
                        append_comma(buf, pretty);
                    }
                    if pretty {
                        newline_and_indent(buf, depth);
                    }
                    let child = if is_array {
                        self.at(i)
                    } else {
                        let (key, child) = members.next().expect("there are as many as counted");
                        double_quote(key, buf);
                        buf.extend(b": ");
                        child
                    };
                    child.write(buf, true, pretty, depth, max)?;
                }
                if pretty && count > 0 {
                    newline_and_indent(buf, depth - 1);
                }
                buf.push(if is_array { b']' } else { b'}' });
            }
            Scalar::Error => return Err(JsonError::Internal("JSON wrapper: unexpected type")),
        }
        if buf.len() > max {
            return Err(JsonError::PacketOverflow);
        }
        Ok(())
    }

    /// `compare`: strings in `cs`, or by their bytes.
    pub fn compare(self, other: JsonRef, cs: Option<&CharsetInfo>) -> Ordering {
        use Scalar::*;
        let (a, b) = (self.scalar(), other.scalar());
        let strings = |a: &[u8], b: &[u8]| compare_json_strings(a, b, cs);
        match (a, b) {
            (Null, Null) => Ordering::Equal,
            (Boolean(a), Boolean(b)) => a.cmp(&b),
            (Int(a), Int(b)) => a.cmp(&b),
            (Int(a), Uint(b)) => i128::from(a).cmp(&b.into()),
            (Uint(a), Int(b)) => i128::from(a).cmp(&b.into()),
            (Uint(a), Uint(b)) => a.cmp(&b),
            (Double(a), Double(b)) => compare_doubles(a, b),
            (Double(a), Int(b)) => compare_double_int(a, b as f64, || MyDecimal::from(b)),
            (Double(a), Uint(b)) => compare_double_int(a, b as f64, || MyDecimal::from(b)),
            (Int(a), Double(b)) => compare_double_int(b, a as f64, || MyDecimal::from(a)).reverse(),
            (Uint(a), Double(b)) => compare_double_int(b, a as f64, || MyDecimal::from(a)).reverse(),
            (Decimal(a), Decimal(b)) if a.is_zero() && b.is_zero() => Ordering::Equal,
            (Decimal(a), Decimal(b)) => my_decimal_cmp(&a, &b),
            (Decimal(a), Int(b)) => compare_decimal_int(&a, &MyDecimal::from(b)),
            (Decimal(a), Uint(b)) => compare_decimal_int(&a, &MyDecimal::from(b)),
            (Decimal(a), Double(b)) => compare_decimal_double(&a, b),
            (Int(a), Decimal(b)) => compare_decimal_int(&b, &MyDecimal::from(a)).reverse(),
            (Uint(a), Decimal(b)) => compare_decimal_int(&b, &MyDecimal::from(a)).reverse(),
            (Double(a), Decimal(b)) => compare_decimal_double(&b, a).reverse(),
            (String(a), String(b)) => strings(a, b),
            (Date(a), Date(b)) => a.for_comparison().cmp(&b.for_comparison()),
            (Time(a), Time(b)) => a.for_comparison().cmp(&b.for_comparison()),
            (Datetime(a) | Timestamp(a), Datetime(b) | Timestamp(b)) => a.cmp(&b),
            (Opaque(tp, a), Opaque(other_tp, b)) => tp.cmp(&other_tp).then_with(|| compare_json_strings(a, b, None)),
            (Array, Array) => {
                let (n, m) = (self.length(), other.length());
                (0..n.min(m))
                    .map(|i| self.at(i).compare(other.at(i), cs))
                    .find(|c| c.is_ne())
                    .unwrap_or(n.cmp(&m))
            }
            (Object, Object) => self.length().cmp(&other.length()).then_with(|| {
                let pairs = self.members().zip(other.members());
                pairs
                    .map(|(a, b)| a.0.cmp(b.0).then_with(|| a.1.compare(b.1, cs)))
                    .find(|c| c.is_ne())
                    .unwrap_or(Ordering::Equal)
            }),
            _ => {
                let rank = |t| match t {
                    JsonType::Int | JsonType::Uint | JsonType::Double => JsonType::Decimal,
                    JsonType::Timestamp => JsonType::Datetime,
                    t => t,
                };
                // Of two broken values the first counts as greater.
                rank(self.json_type())
                    .cmp(&rank(other.json_type()))
                    .then(Ordering::Greater)
            }
        }
    }

    /// `coerce_int`: with whether it is unsigned.
    pub fn coerce_int(self) -> (Coerced<i64>, bool) {
        let bad = |v, code| Coerced::bad(Some(v), "INTEGER", code);
        match self.scalar() {
            Scalar::Uint(v) => (Coerced::good(v as i64), true),
            Scalar::Int(v) => (Coerced::good(v), false),
            Scalar::Boolean(v) => (Coerced::good(v.into()), true),
            Scalar::Decimal(v) => {
                let (_, n) = my_decimal2int(&mut (), E_DEC_FATAL_ERROR, &v, !v.sign);
                (Coerced::good(n), !v.sign)
            }
            Scalar::String(s) => {
                let read = my_strtoll10(s);
                let good = read.error <= 0 && read.end == s.len();
                let result = if good {
                    Coerced::good(read.value)
                } else if read.error == MY_ERRNO_ERANGE {
                    bad(read.value, ER_NUMERIC_JSON_VALUE_OUT_OF_RANGE)
                } else {
                    bad(read.value, ER_INVALID_JSON_VALUE_FOR_CAST)
                };
                (result, read.error == 0)
            }
            Scalar::Double(v) => {
                let result = if v <= i64::MIN as f64 {
                    bad(i64::MIN, ER_NUMERIC_JSON_VALUE_OUT_OF_RANGE)
                } else if v >= i64::MAX as f64 {
                    bad(i64::MAX, ER_NUMERIC_JSON_VALUE_OUT_OF_RANGE)
                } else {
                    Coerced::good(v.round_ties_even() as i64)
                };
                (result, false)
            }
            _ => (bad(0, ER_INVALID_JSON_VALUE_FOR_CAST), false),
        }
    }

    /// `coerce_real`
    pub fn coerce_real(self) -> Coerced<f64> {
        Coerced::good(match self.scalar() {
            Scalar::Decimal(v) => my_decimal2double(&v),
            Scalar::Double(v) => v,
            Scalar::Int(v) => v as f64,
            Scalar::Uint(v) => v as f64,
            Scalar::Boolean(v) => v.into(),
            Scalar::String(s) => {
                let read = my_charset_utf8mb4_bin.strntod(s);
                if read.error != 0 || read.end != s.len() {
                    let code = if read.error != 0 && read.value != 0.0 && read.end > 0 {
                        ER_NUMERIC_JSON_VALUE_OUT_OF_RANGE
                    } else {
                        ER_INVALID_JSON_VALUE_FOR_CAST
                    };
                    return Coerced::bad(Some(read.value), "DOUBLE", code);
                }
                read.value
            }
            _ => return Coerced::bad(Some(0.0), "DOUBLE", ER_INVALID_JSON_VALUE_FOR_CAST),
        })
    }

    /// `coerce_decimal`
    pub fn coerce_decimal(self) -> Coerced<MyDecimal> {
        let mut d = MyDecimal::default();
        let bad = |d, code| Coerced::bad(Some(d), "DECIMAL", code);
        match self.scalar() {
            Scalar::Decimal(v) => d = v,
            Scalar::String(s) => {
                let error = str2my_decimal(&mut (), E_DEC_OOM, s, &mut d);
                if error == E_DEC_OVERFLOW {
                    return bad(d, ER_NUMERIC_JSON_VALUE_OUT_OF_RANGE);
                }
                if error != E_DEC_OK {
                    return bad(d, ER_INVALID_JSON_VALUE_FOR_CAST);
                }
            }
            Scalar::Double(v) => {
                if double2my_decimal(&mut (), E_DEC_FATAL_ERROR, v, &mut d) != E_DEC_OK {
                    return bad(d, ER_NUMERIC_JSON_VALUE_OUT_OF_RANGE);
                }
            }
            // MySQL reads an unsigned number as a signed one here.
            Scalar::Int(v) => d = MyDecimal::from(v),
            Scalar::Uint(v) => d = MyDecimal::from(v as i64),
            Scalar::Boolean(v) => d = MyDecimal::from(v as u64),
            _ => return bad(d, ER_INVALID_JSON_VALUE_FOR_CAST),
        }
        Coerced::good(d)
    }

    /// `coerce_datetime`
    pub fn coerce_datetime(self, flags: MyTimeFlags) -> Coerced<MysqlTime> {
        let mut status = MysqlTimeStatus::default();
        let mut dt = MysqlTime::ZERO_DATETIME;
        match self.scalar() {
            Scalar::Datetime(v) | Scalar::Timestamp(v) => dt = TIME_from_longlong_datetime_packed(v),
            Scalar::Date(d) => dt = d.to_datetime(),
            Scalar::String(s) if !str_to_datetime(s, &mut dt, flags, &mut status) && status.warnings == 0 => {}
            _ => return Coerced::bad(None, "DATETIME/TIMESTAMP", ER_INVALID_JSON_VALUE_FOR_CAST),
        }
        Coerced {
            value: (!check_date(&dt, non_zero_date(&dt), flags, &mut 0)).then_some(dt),
            error: None,
            status: Some(status),
        }
    }

    /// `coerce_time`
    pub fn coerce_time(self) -> Coerced<TimeVal> {
        let mut status = MysqlTimeStatus::default();
        let mut time = MysqlTime {
            time_type: TimestampType::Time,
            ..Default::default()
        };
        let value = match self.scalar() {
            Scalar::Time(v) => v,
            Scalar::String(s) if !str_to_time(s, &mut time, &mut status, TIME_STRICT_COLON) && status.warnings == 0 => {
                TimeVal::strip_date(&time)
            }
            _ => return Coerced::bad(None, "TIME", ER_INVALID_JSON_VALUE_FOR_CAST),
        };
        Coerced {
            value: Some(value),
            error: None,
            status: Some(status),
        }
    }

    /// `coerce_date`
    pub fn coerce_date(self, flags: MyTimeFlags) -> Coerced<DateVal> {
        let mut status = MysqlTimeStatus::default();
        let mut dt = MysqlTime::ZERO_DATETIME;
        let date = match self.scalar() {
            Scalar::Date(v) => v,
            Scalar::Datetime(v) | Scalar::Timestamp(v) => DateVal::strip_time(&TIME_from_longlong_datetime_packed(v)),
            Scalar::String(s) if !str_to_datetime(s, &mut dt, 0, &mut status) && status.warnings == 0 => {
                DateVal::strip_time(&dt)
            }
            _ => return Coerced::bad(None, "DATE", ER_INVALID_JSON_VALUE_FOR_CAST),
        };
        Coerced {
            value: (date.check_date(flags) == 0).then_some(date),
            error: None,
            status: Some(status),
        }
    }

    /// `make_sort_key`: as many bytes of the key as `to` takes. `true`: it is a container, of which only the size is in the key, and that
    /// deserves a warning.
    pub fn make_sort_key(self, to: &mut [u8]) -> (usize, bool) {
        let mut key = SortKey { to, pos: 0 };
        let mut text = [0; 128];
        match self.scalar() {
            Scalar::Null => key.append(&[0]),
            Scalar::Decimal(v) => {
                let (error, length) = decimal2string(&v, &mut text, 0, 0);
                if error == E_DEC_OK {
                    key.append_number(&text[..length], v.sign);
                }
            }
            Scalar::Int(v) => {
                let length = mysys::int2str::longlong10_to_str(v, &mut text, false);
                key.append_number(&text[..length], v < 0);
            }
            Scalar::Uint(v) => {
                let length = mysys::int2str::longlong10_to_str(v as i64, &mut text, true);
                key.append_number(&text[..length], false);
            }
            Scalar::Double(v) => {
                let (length, _) = my_gcvt(v, GcvtArg::Double, MY_GCVT_MAX_FIELD_WIDTH, &mut text);
                key.append_number(&text[..length], v < 0.0);
            }
            Scalar::String(v) => {
                key.append(&[4]);
                key.append_str_and_len(v);
            }
            kind @ (Scalar::Object | Scalar::Array) => {
                key.append(&[if matches!(kind, Scalar::Object) { 5 } else { 6 }]);
                key.append(&(self.length() as u32).to_be_bytes());
                return (key.pos, true);
            }
            Scalar::Boolean(v) => key.append(&[if v { 8 } else { 7 }]),
            Scalar::Date(v) => key.append_packed(9, date_to_json_storage(v)),
            Scalar::Time(v) => key.append_packed(10, time_to_json_storage(v)),
            Scalar::Datetime(v) | Scalar::Timestamp(v) => key.append_packed(11, v),
            Scalar::Opaque(tp, v) => {
                key.append(&[12, tp]);
                key.append_str_and_len(v);
            }
            Scalar::Error => {}
        }
        (key.pos, false)
    }

    /// `make_hash_key`: equal values have the same one.
    pub fn make_hash_key(self, hash: u64) -> u64 {
        let mut hasher = CrcHasher(hash);
        self.hash(&mut hasher);
        hasher.0
    }

    /// `make_hash_key_common`
    pub(crate) fn hash(self, hasher: &mut impl Hasher) {
        match self.scalar() {
            Scalar::Null => hasher.add_character(0),
            Scalar::Decimal(v) => hasher.add_double(my_decimal2double(&v)),
            Scalar::Int(v) => hasher.add_double(v as f64),
            Scalar::Uint(v) => hasher.add_double(v as f64),
            Scalar::Double(v) => hasher.add_double(v),
            Scalar::String(v) | Scalar::Opaque(_, v) => hasher.add_string(v),
            Scalar::Object => {
                hasher.add_character(5);
                for (key, value) in self.members() {
                    hasher.add_string(key);
                    value.hash(hasher);
                    hasher.add_integer(hasher.hash_value());
                }
            }
            Scalar::Array => {
                hasher.add_character(6);
                for i in 0..self.length() {
                    self.at(i).hash(hasher);
                    hasher.add_integer(hasher.hash_value());
                }
            }
            Scalar::Boolean(v) => hasher.add_character(if v { 8 } else { 7 }),
            Scalar::Date(v) => hasher.add_string(&date_to_json_storage(v).to_le_bytes()),
            Scalar::Time(v) => hasher.add_string(&time_to_json_storage(v).to_le_bytes()),
            Scalar::Datetime(v) | Scalar::Timestamp(v) => hasher.add_string(&v.to_le_bytes()),
            Scalar::Error => {}
        }
    }

    /// Appends bytes that are the same for equal values and for no others.
    pub fn append_distinct_key(self, key: &mut Vec<u8>) {
        let string = |key: &mut Vec<u8>, tp: u8, s: &[u8]| {
            key.push(tp);
            key.extend(s.len().to_le_bytes());
            key.extend(s);
        };
        let decimal = |key: &mut Vec<u8>, v: &MyDecimal| {
            let mut text = [0; 128];
            let (_, mut length) = decimal2string(v, &mut text, 0, 0);
            if text[..length].contains(&b'.') {
                while text[length - 1] == b'0' {
                    length -= 1;
                }
                length -= (text[length - 1] == b'.') as usize;
            }
            string(key, 1, if v.is_zero() { b"0" } else { &text[..length] });
        };
        match self.scalar() {
            Scalar::Int(v) => decimal(key, &MyDecimal::from(v)),
            Scalar::Uint(v) => decimal(key, &MyDecimal::from(v)),
            Scalar::Decimal(v) => decimal(key, &v),
            Scalar::Double(v) => {
                let mut d = MyDecimal::default();
                if double2decimal(v, &mut d) == E_DEC_OK {
                    decimal(key, &d);
                } else {
                    // No decimal is equal to it.
                    string(key, 2, &v.to_le_bytes());
                }
            }
            Scalar::String(v) => string(key, 4, v),
            Scalar::Opaque(tp, v) => {
                key.push(tp);
                string(key, 12, v);
            }
            Scalar::Array => {
                string(key, 6, &self.length().to_le_bytes());
                (0..self.length()).for_each(|i| self.at(i).append_distinct_key(key));
            }
            Scalar::Object => {
                string(key, 5, &self.length().to_le_bytes());
                for (name, value) in self.members() {
                    string(key, 4, name);
                    value.append_distinct_key(key);
                }
            }
            _ => {
                let mut sort_key = [0; 16];
                let (length, _) = self.make_sort_key(&mut sort_key);
                string(key, 3, &sort_key[..length]);
            }
        }
    }

    /// `get_free_space`
    pub fn free_space(self) -> Result<usize, JsonError> {
        match self {
            JsonRef::Dom(_) => Ok(0),
            JsonRef::Binary(value) => value.free_space(),
        }
    }
}

/// `compare_numbers`: what does not compare counts as equal.
fn compare_doubles(a: f64, b: f64) -> Ordering {
    a.partial_cmp(&b).unwrap_or(Ordering::Equal)
}

/// `compare_json_strings`
fn compare_json_strings(a: &[u8], b: &[u8], cs: Option<&CharsetInfo>) -> Ordering {
    match cs {
        Some(cs) if !std::ptr::eq(cs, my_charset_bin) => cs.strnncollsp(a, b).cmp(&0),
        _ => a.cmp(b),
    }
}

/// `compare_json_decimal_double`
fn compare_decimal_double(a: &MyDecimal, b: f64) -> Ordering {
    let is_negative = a.sign && !a.is_zero();
    let further = if is_negative { Ordering::Greater } else { Ordering::Less };
    if is_negative != (b < 0.0) {
        return further.reverse();
    }
    match (a.is_zero(), b == 0.0) {
        (true, true) => return Ordering::Equal,
        (true, false) => return Ordering::Less,
        (false, true) => return Ordering::Greater,
        _ => {}
    }
    let mut d = MyDecimal::default();
    match double2decimal(b, &mut d) {
        E_DEC_OK => my_decimal_cmp(a, &d),
        // The number is beyond every decimal.
        E_DEC_OVERFLOW => further,
        // Digits were cut: it is a little further from zero than the decimal.
        E_DEC_TRUNCATED => my_decimal_cmp(a, &d).then(further),
        _ => Ordering::Greater,
    }
}

/// `compare_json_decimal_int`, `compare_json_decimal_uint`
fn compare_decimal_int(a: &MyDecimal, b: &MyDecimal) -> Ordering {
    if a.is_zero() && b.is_zero() {
        return Ordering::Equal;
    }
    my_decimal_cmp(a, b)
}

/// `compare_json_double_int`, `compare_json_double_uint`
fn compare_double_int(a: f64, b: f64, exact: impl Fn() -> MyDecimal) -> Ordering {
    if a < b {
        return Ordering::Less;
    }
    if a > b {
        return Ordering::Greater;
    }
    // The integer may have lost digits as a double.
    compare_decimal_double(&exact(), a).reverse()
}

/// `Wrapper_sort_key`
struct SortKey<'t> {
    to: &'t mut [u8],
    pos: usize,
}

/// `VARLEN_PREFIX`
const VARLEN_PREFIX: usize = 4;
/// `MAX_NUMBER_SORT_PAD`
const MAX_NUMBER_SORT_PAD: usize = DECIMAL_MAX_POSSIBLE_PRECISION + VARLEN_PREFIX + 3;

impl SortKey<'_> {
    fn append(&mut self, bytes: &[u8]) {
        let n = bytes.len().min(self.to.len() - self.pos);
        self.to[self.pos..self.pos + n].copy_from_slice(&bytes[..n]);
        self.pos += n;
    }

    fn append_packed(&mut self, tp: u8, packed: i64) {
        self.append(&[tp]);
        self.append(&(packed as u64 ^ 1 << 63).to_be_bytes());
    }

    /// The string, and behind it its length, if there is room for both.
    fn append_str_and_len(&mut self, s: &[u8]) {
        let remaining = self.to.len() - self.pos;
        let for_length = if s.len() <= remaining {
            0
        } else {
            VARLEN_PREFIX.min(remaining)
        };
        let for_string = remaining - for_length;
        self.append(&s[..s.len().min(for_string)]);
        if for_string > 0 {
            self.append(&(s.len() as u32).to_be_bytes()[..for_length]);
        }
    }

    /// `make_json_numeric_sort_key`: the sign, the exponent, and the digits without leading zeros.
    fn append_number(&mut self, text: &[u8], negative: bool) {
        let end = text.iter().position(|&c| c == b'e').unwrap_or(text.len());
        let digits = &text[..end];
        let Some(first) = digits.iter().position(|c| matches!(c, b'1'..=b'9')) else {
            return self.append(&[2]);
        };
        let mut exponent = if end < text.len() {
            let text = std::str::from_utf8(&text[end + 1..]).unwrap_or("0");
            text.parse::<i64>().unwrap_or(0)
        } else {
            let point = digits.iter().position(|&c| c == b'.').unwrap_or(digits.len());
            point as i64 - first as i64 - (first < point) as i64
        };
        self.append(&[if negative { 1 } else { 3 }]);
        if negative {
            exponent = -exponent;
        }
        self.append(&(exponent as i16 as u16 ^ 1 << 15).to_be_bytes());
        for &c in digits[first..].iter().filter(|c| c.is_ascii_digit()) {
            self.append(&[if negative { b'9' - c + b'0' } else { c }]);
        }
        let pad = [if negative { b'9' } else { b'0' }; MAX_NUMBER_SORT_PAD];
        self.append(&pad[..MAX_NUMBER_SORT_PAD.saturating_sub(self.pos)]);
    }
}

/// `sort_and_remove_dups`
fn sorted_indices(array: JsonRef) -> Vec<usize> {
    let mut v: Vec<usize> = (0..array.length()).collect();
    v.sort_unstable_by(|&a, &b| array.at(a).compare(array.at(b), None));
    v.dedup_by(|a, b| array.at(*a).compare(array.at(*b), None).is_eq());
    v
}

/// `json_wrapper_contains`: `JSON_CONTAINS`.
pub fn json_wrapper_contains(doc: JsonRef, containee: JsonRef) -> bool {
    match doc.json_type() {
        JsonType::Object => {
            containee.json_type() == JsonType::Object
                && containee.length() <= doc.length()
                && containee
                    .members()
                    .all(|(key, value)| doc.lookup(key).is_some_and(|found| json_wrapper_contains(found, value)))
        }
        JsonType::Array => {
            // What is no array counts as its own only element.
            let (d, c) = (sorted_indices(doc), sorted_indices(containee));
            let c = if containee.is_array() { c } else { vec![0] };
            let mut doc_i = 0;
            c.iter().all(|&c| {
                let candidate = containee.at(c);
                if candidate.is_array() {
                    for (tmp, &d) in d.iter().enumerate().skip(doc_i) {
                        let element = doc.at(d);
                        match element.json_type().cmp(&JsonType::Array) {
                            Ordering::Less => doc_i = tmp,
                            Ordering::Greater => break,
                            Ordering::Equal if json_wrapper_contains(element, candidate) => return true,
                            Ordering::Equal => {}
                        }
                    }
                    return false;
                }
                d[doc_i..].iter().any(|&d| {
                    let element = doc.at(d);
                    if element.is_scalar() {
                        element.compare(candidate, None).is_eq()
                    } else {
                        json_wrapper_contains(element, candidate)
                    }
                })
            })
        }
        _ => doc.compare(containee, None).is_eq(),
    }
}
