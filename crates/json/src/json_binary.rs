// Copyright (c) 2015, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql-common/json_binary.h, sql-common/json_binary.cc.

//! The binary format, in which a JSON column lies in its table.
//!
//! A document is a type byte and a value. An array or object is: the number of elements, its size in bytes, for an object the offset and the
//! length of each key, for each value its type and its offset, then the keys and the values. Numbers and offsets are little-endian, of two bytes
//! in a small container and of four in a large one; offsets count from the start of the container. A literal or a small integer stands in
//! place of its offset. Keys are ordered by length, then by bytes. A string has its length before it, seven bits a byte.

use crate::json_dom::field_type;
use crate::json_parse::JSON_DOCUMENT_MAX_DEPTH;
use crate::{JsonDom, JsonError, JsonRef};
use mysys::decimal::{E_DEC_ERROR, E_DEC_OK};
use mysys::my_decimal::{MyDecimal, binary2my_decimal, my_decimal_get_binary_size, my_decimal2binary};
use mysys::{DateVal, TimeVal};

const SMALL_OBJECT: u8 = 0;
const LARGE_OBJECT: u8 = 1;
const SMALL_ARRAY: u8 = 2;
const LARGE_ARRAY: u8 = 3;
const LITERAL: u8 = 4;
const INT16: u8 = 5;
const UINT16: u8 = 6;
const INT32: u8 = 7;
const UINT32: u8 = 8;
const INT64: u8 = 9;
const UINT64: u8 = 10;
const DOUBLE: u8 = 11;
const STRING: u8 = 12;
const OPAQUE: u8 = 15;

const NULL_LITERAL: u8 = 0;
const TRUE_LITERAL: u8 = 1;
const FALSE_LITERAL: u8 = 2;

/// A value in the format, not yet read further than its head.
#[derive(Clone, Copy, Debug)]
pub enum Value<'a> {
    Null,
    Bool(bool),
    Int(i64),
    Uint(u64),
    Double(f64),
    String(&'a [u8]),
    /// With the number of its type.
    Opaque(u8, &'a [u8]),
    Container(Container<'a>),
    /// It is no JSON.
    Error,
}

#[derive(Clone, Copy, Debug)]
pub struct Container<'a> {
    /// The document it stands in, and where.
    root: &'a [u8],
    pub(crate) start: usize,
    pub(crate) length: usize,
    pub count: usize,
    pub is_object: bool,
    pub is_large: bool,
}

pub(crate) fn offset_size(large: bool) -> usize {
    if large { 4 } else { 2 }
}

pub(crate) fn key_entry_size(large: bool) -> usize {
    offset_size(large) + 2
}

pub(crate) fn value_entry_size(large: bool) -> usize {
    offset_size(large) + 1
}

fn read_offset_or_size(data: &[u8], large: bool) -> usize {
    if large {
        u32::from_le_bytes([data[0], data[1], data[2], data[3]]) as usize
    } else {
        u16::from_le_bytes([data[0], data[1]]) as usize
    }
}

pub(crate) fn write_offset_or_size(dest: &mut [u8], v: usize, large: bool) {
    if large {
        dest[..4].copy_from_slice(&(v as u32).to_le_bytes());
    } else {
        dest[..2].copy_from_slice(&(v as u16).to_le_bytes());
    }
}

/// Whether a value of the type stands in place of its offset.
pub(crate) fn inlined_type(tp: u8, large: bool) -> bool {
    matches!(tp, LITERAL | INT16 | UINT16) || large && matches!(tp, INT32 | UINT32)
}

/// Why writing ends.
enum Stop {
    /// `VALUE_TOO_BIG`: for this size of offsets, or altogether.
    TooBig,
    Failed(JsonError),
}

/// `json_binary::serialize`
pub fn serialize(dom: &JsonDom, dest: &mut Vec<u8>) -> Result<(), JsonError> {
    dest.clear();
    dest.push(0);
    serialize_json_value(dom, 0, 0, false, dest).map_err(|stop| match stop {
        Stop::TooBig => JsonError::ValueTooBig,
        Stop::Failed(e) => e,
    })
}

fn append_offset_or_size(dest: &mut Vec<u8>, v: usize, large: bool) {
    let at = dest.len();
    dest.resize(at + offset_size(large), 0);
    write_offset_or_size(&mut dest[at..], v, large);
}

fn append_variable_length(dest: &mut Vec<u8>, mut length: usize) {
    while length > 0x7F {
        dest.push(length as u8 | 0x80);
        length >>= 7;
    }
    dest.push(length as u8);
}

/// The length and how many bytes it takes.
fn read_variable_length(data: &[u8]) -> Option<(usize, usize)> {
    let mut length = 0u64;
    for (i, &b) in data.iter().take(5).enumerate() {
        length |= u64::from(b & 0x7F) << (7 * i);
        if b & 0x80 == 0 {
            return (length <= u32::MAX.into()).then_some((length as usize, i + 1));
        }
    }
    None
}

fn check_size(v: usize, large: bool) -> Result<(), Stop> {
    let limit = if large { u32::MAX as usize } else { u16::MAX as usize };
    if v > limit { Err(Stop::TooBig) } else { Ok(()) }
}

/// `attempt_inline_value`: writes the type at `pos` and the value behind it, if it is a small one.
pub(crate) fn attempt_inline_value(value: &JsonDom, dest: &mut [u8], pos: usize, large: bool) -> bool {
    let (v, tp) = match *value {
        JsonDom::Null => (NULL_LITERAL as usize, LITERAL),
        JsonDom::Boolean(b) => (if b { TRUE_LITERAL } else { FALSE_LITERAL } as usize, LITERAL),
        JsonDom::Int(v) if i16::try_from(v).is_ok() => (v as usize, INT16),
        JsonDom::Int(v) if large && i32::try_from(v).is_ok() => (v as usize, INT32),
        JsonDom::Uint(v) if v <= u16::MAX.into() => (v as usize, UINT16),
        JsonDom::Uint(v) if large && v <= u32::MAX.into() => (v as usize, UINT32),
        _ => return false,
    };
    dest[pos] = tp;
    write_offset_or_size(&mut dest[pos + 1..], v, large);
    true
}

/// `serialize_json_array`, `serialize_json_object`
fn serialize_container(dom: &JsonDom, large: bool, depth: usize, dest: &mut Vec<u8>) -> Result<(), Stop> {
    let start = dest.len();
    let depth = depth + 1;
    if depth > JSON_DOCUMENT_MAX_DEPTH {
        return Err(Stop::Failed(JsonError::TooDeep));
    }
    let size = match dom {
        JsonDom::Object(object) => object.len(),
        JsonDom::Array(array) => array.len(),
        _ => unreachable!("it is a container"),
    };
    check_size(size, large)?;
    append_offset_or_size(dest, size, large);
    let size_pos = dest.len();
    append_offset_or_size(dest, 0, large);
    let entry_size = value_entry_size(large);
    if let JsonDom::Object(object) = dom {
        let mut offset = dest.len() + size * (key_entry_size(large) + entry_size) - start;
        for (key, _) in object.members() {
            if key.len() > u16::MAX.into() {
                return Err(Stop::Failed(JsonError::KeyTooBig));
            }
            check_size(offset, large)?;
            append_offset_or_size(dest, offset, large);
            append_offset_or_size(dest, key.len(), false);
            offset += key.len();
        }
    }
    let mut entry_pos = dest.len();
    dest.resize(dest.len() + size * entry_size, 0);
    let mut child = |child: &JsonDom, dest: &mut Vec<u8>| {
        if !attempt_inline_value(child, dest, entry_pos, large) {
            let offset = dest.len() - start;
            check_size(offset, large)?;
            write_offset_or_size(&mut dest[entry_pos + 1..], offset, large);
            serialize_json_value(child, entry_pos, depth, !large, dest)?;
        }
        entry_pos += entry_size;
        Ok(())
    };
    match dom {
        JsonDom::Object(object) => {
            object.members().for_each(|(key, _)| dest.extend(key));
            object.members().try_for_each(|(_, c)| child(c, dest))?;
        }
        JsonDom::Array(array) => array.iter().try_for_each(|c| child(c, dest))?,
        _ => {}
    }
    let bytes = dest.len() - start;
    check_size(bytes, large)?;
    write_offset_or_size(&mut dest[size_pos..], bytes, large);
    Ok(())
}

fn serialize_opaque(tp: u8, value: &[u8], type_pos: usize, dest: &mut Vec<u8>) {
    dest.push(tp);
    append_variable_length(dest, value.len());
    dest.extend(value);
    dest[type_pos] = OPAQUE;
}

fn serialize_json_value(
    dom: &JsonDom,
    type_pos: usize,
    depth: usize,
    small_parent: bool,
    dest: &mut Vec<u8>,
) -> Result<(), Stop> {
    let start = dest.len();
    let tp = match dom {
        JsonDom::Array(_) | JsonDom::Object(_) => {
            let [small, large] = match dom {
                JsonDom::Array(_) => [SMALL_ARRAY, LARGE_ARRAY],
                _ => [SMALL_OBJECT, LARGE_OBJECT],
            };
            dest[type_pos] = small;
            match serialize_container(dom, false, depth, dest) {
                // The parent has to be written anew with large offsets, too.
                Err(Stop::TooBig) if !small_parent => {
                    dest.truncate(start);
                    dest[type_pos] = large;
                    return serialize_container(dom, true, depth, dest);
                }
                result => return result,
            }
        }
        JsonDom::String(s) => {
            append_variable_length(dest, s.len());
            dest.extend(s);
            STRING
        }
        &JsonDom::Int(v) => {
            if let Ok(v) = i16::try_from(v) {
                dest.extend(v.to_le_bytes());
                INT16
            } else if let Ok(v) = i32::try_from(v) {
                dest.extend(v.to_le_bytes());
                INT32
            } else {
                dest.extend(v.to_le_bytes());
                INT64
            }
        }
        &JsonDom::Uint(v) => {
            if let Ok(v) = u16::try_from(v) {
                dest.extend(v.to_le_bytes());
                UINT16
            } else if let Ok(v) = u32::try_from(v) {
                dest.extend(v.to_le_bytes());
                UINT32
            } else {
                dest.extend(v.to_le_bytes());
                UINT64
            }
        }
        JsonDom::Double(v) => {
            dest.extend(v.to_le_bytes());
            DOUBLE
        }
        JsonDom::Null => {
            dest.push(NULL_LITERAL);
            LITERAL
        }
        JsonDom::Boolean(v) => {
            dest.push(if *v { TRUE_LITERAL } else { FALSE_LITERAL });
            LITERAL
        }
        JsonDom::Opaque(tp, value) => {
            serialize_opaque(*tp, value, type_pos, dest);
            return Ok(());
        }
        JsonDom::Decimal(d) => {
            let binary = decimal_to_binary(d).ok_or(Stop::Failed(JsonError::Internal("JSON serialization failed")))?;
            serialize_opaque(field_type::NEWDECIMAL, &binary, type_pos, dest);
            return Ok(());
        }
        JsonDom::Time(_) | JsonDom::Date(_) | JsonDom::Datetime(_) | JsonDom::Timestamp(_) => {
            let (tp, packed) = packed_temporal(dom);
            serialize_opaque(tp, &packed, type_pos, dest);
            return Ok(());
        }
    };
    dest[type_pos] = tp;
    Ok(())
}

/// `Json_decimal::get_binary`: precision, scale, and the number as a DECIMAL column has it.
pub(crate) fn decimal_to_binary(d: &MyDecimal) -> Option<Vec<u8>> {
    let precision = d.precision();
    let mut out = vec![0; 2 + my_decimal_get_binary_size(precision, d.frac as u32)];
    out[0] = precision as u8;
    out[1] = d.frac as u8;
    (my_decimal2binary(&mut (), E_DEC_ERROR, d, &mut out[2..], precision as i32, d.frac) == E_DEC_OK).then_some(out)
}

/// `Json_decimal::convert_from_binary`
pub(crate) fn decimal_from_binary(bin: &[u8]) -> Option<MyDecimal> {
    let (&[precision, scale], number) = bin.split_first_chunk()?;
    // What no decimal can have is refused before its size is reckoned.
    if precision as usize > mysys::my_decimal::DECIMAL_MAX_POSSIBLE_PRECISION || scale > precision.max(30) {
        return None;
    }
    let mut d = MyDecimal::default();
    let good = my_decimal_get_binary_size(precision.into(), scale.into()) == number.len()
        && binary2my_decimal(
            &mut (),
            E_DEC_ERROR,
            number,
            &mut d,
            precision.into(),
            scale.into(),
            true,
        ) == E_DEC_OK;
    good.then_some(d)
}

/// `to_packed` of a date or time, with the number of its type.
pub(crate) fn packed_temporal(dom: &JsonDom) -> (u8, [u8; 8]) {
    let (tp, packed) = match *dom {
        JsonDom::Date(d) => (field_type::DATE, date_to_json_storage(d)),
        JsonDom::Time(t) => (field_type::TIME, time_to_json_storage(t)),
        JsonDom::Datetime(packed) => (field_type::DATETIME, packed),
        JsonDom::Timestamp(packed) => (field_type::TIMESTAMP, packed),
        _ => unreachable!("it is no date or time"),
    };
    (tp, packed.to_le_bytes())
}

pub(crate) fn time_to_json_storage(t: TimeVal) -> i64 {
    let v = i64::from(t.hour()) << 36
        | i64::from(t.minute()) << 30
        | i64::from(t.second()) << 24
        | i64::from(t.microsecond());
    if t.is_negative() { -v } else { v }
}

pub(crate) fn time_from_json_storage(v: i64) -> TimeVal {
    let u = v.unsigned_abs();
    let part = |shift: u32, bits: u32| (u >> shift) as u32 % (1 << bits);
    TimeVal::new(v < 0, part(36, 10), part(30, 6), part(24, 6), part(0, 24))
}

pub(crate) fn date_to_json_storage(d: DateVal) -> i64 {
    i64::from(d.year() * 13 + d.month()) << 46 | i64::from(d.day()) << 41
}

pub(crate) fn date_from_json_storage(v: i64) -> DateVal {
    let year_month = (v >> 46) as u32 % (1 << 17);
    DateVal::new(year_month / 13, year_month % 13, (v >> 41) as u32 % (1 << 5))
}

fn parse_scalar(tp: u8, data: &[u8]) -> Option<Value<'_>> {
    Some(match tp {
        LITERAL => match *data.first()? {
            NULL_LITERAL => Value::Null,
            TRUE_LITERAL => Value::Bool(true),
            FALSE_LITERAL => Value::Bool(false),
            _ => return None,
        },
        INT16 => Value::Int(i16::from_le_bytes(*data.first_chunk()?).into()),
        INT32 => Value::Int(i32::from_le_bytes(*data.first_chunk()?).into()),
        INT64 => Value::Int(i64::from_le_bytes(*data.first_chunk()?)),
        UINT16 => Value::Uint(u16::from_le_bytes(*data.first_chunk()?).into()),
        UINT32 => Value::Uint(u32::from_le_bytes(*data.first_chunk()?).into()),
        UINT64 => Value::Uint(u64::from_le_bytes(*data.first_chunk()?)),
        DOUBLE => Value::Double(f64::from_le_bytes(*data.first_chunk()?)),
        STRING => {
            let (length, n) = read_variable_length(data)?;
            Value::String(data[n..].get(..length)?)
        }
        OPAQUE => {
            let (&tp, data) = data.split_first()?;
            let (length, n) = read_variable_length(data)?;
            Value::Opaque(tp, data[n..].get(..length)?)
        }
        _ => return None,
    })
}

/// `parse_value`: the value of the type at `start`, which does not go beyond `end`.
fn parse_value(root: &[u8], tp: u8, start: usize, end: usize) -> Option<Value<'_>> {
    let (is_object, is_large) = match tp {
        SMALL_OBJECT => (true, false),
        LARGE_OBJECT => (true, true),
        SMALL_ARRAY => (false, false),
        LARGE_ARRAY => (false, true),
        _ => return parse_scalar(tp, &root[start..end]),
    };
    let data = &root[start..end];
    let offset_size = offset_size(is_large);
    if data.len() < 2 * offset_size {
        return None;
    }
    let count = read_offset_or_size(data, is_large);
    let length = read_offset_or_size(&data[offset_size..], is_large);
    let entry = value_entry_size(is_large) + if is_object { key_entry_size(is_large) } else { 0 };
    if length > data.len() || 2 * offset_size + count * entry > length {
        return None;
    }
    Some(Value::Container(Container {
        root,
        start,
        length,
        count,
        is_object,
        is_large,
    }))
}

/// `parse_binary`: an empty document counts as null, which is what an inserted row has where strict mode is off.
pub fn parse_binary(data: &[u8]) -> Value<'_> {
    let Some(&tp) = data.first() else {
        return Value::Null;
    };
    parse_value(data, tp, 1, data.len()).unwrap_or(Value::Error)
}

impl<'a> Container<'a> {
    pub(crate) fn data(&self) -> &'a [u8] {
        &self.root[self.start..self.start + self.length]
    }

    pub(crate) fn key_entry_offset(&self, pos: usize) -> usize {
        2 * offset_size(self.is_large) + key_entry_size(self.is_large) * pos
    }

    pub(crate) fn value_entry_offset(&self, pos: usize) -> usize {
        let first = self.key_entry_offset(if self.is_object { self.count } else { 0 });
        first + value_entry_size(self.is_large) * pos
    }

    /// `element`
    pub fn element(&self, pos: usize) -> Value<'a> {
        self.try_element(pos).unwrap_or(Value::Error)
    }

    fn try_element(&self, pos: usize) -> Option<Value<'a>> {
        if pos >= self.count {
            return None;
        }
        let data = self.data();
        let entry = self.value_entry_offset(pos);
        let end = entry + value_entry_size(self.is_large);
        let tp = data[entry];
        if inlined_type(tp, self.is_large) {
            return parse_scalar(tp, &data[entry + 1..end]);
        }
        let offset = read_offset_or_size(&data[entry + 1..], self.is_large);
        if self.length < offset || offset < end {
            return None;
        }
        parse_value(self.root, tp, self.start + offset, self.start + self.length)
    }

    /// `key`
    pub fn key(&self, pos: usize) -> Option<&'a [u8]> {
        if pos >= self.count {
            return None;
        }
        let entry = &self.data()[self.key_entry_offset(pos)..];
        let offset = read_offset_or_size(entry, self.is_large);
        let length = read_offset_or_size(&entry[offset_size(self.is_large)..], false);
        if offset < self.value_entry_offset(self.count) {
            return None;
        }
        self.data().get(offset..offset + length)
    }

    /// `lookup_index`
    pub fn lookup_index(&self, key: &[u8]) -> Option<usize> {
        let (mut lo, mut hi) = (0, self.count);
        while lo < hi {
            let at = (lo + hi) / 2;
            let found = self.key(at)?;
            match key.len().cmp(&found.len()).then_with(|| key.cmp(found)) {
                std::cmp::Ordering::Greater => lo = at + 1,
                std::cmp::Ordering::Less => hi = at,
                std::cmp::Ordering::Equal => return Some(at),
            }
        }
        None
    }

    /// `element_offsets`: where the value lies; `Some(None)`: in its entry. `None`: the bytes are no JSON.
    fn element_offsets(&self, pos: usize) -> Option<Option<(usize, usize)>> {
        let data = self.data();
        let entry = self.value_entry_offset(pos);
        if entry + value_entry_size(self.is_large) > self.length {
            return None;
        }
        let tp = data[entry];
        if inlined_type(tp, self.is_large) {
            return Some(None);
        }
        let start = read_offset_or_size(&data[entry + 1..], self.is_large);
        if start >= self.length {
            return None;
        }
        let end = match tp {
            INT32 | UINT32 => start + 4,
            INT64 | UINT64 | DOUBLE => start + 8,
            _ => {
                let end_of = |s: &[u8]| s.as_ptr() as usize + s.len() - data.as_ptr() as usize;
                match self.element(pos) {
                    Value::Container(c) => c.start - self.start + c.length,
                    Value::String(s) | Value::Opaque(_, s) => end_of(s),
                    _ => return None,
                }
            }
        };
        (end >= start && end <= self.length).then_some(Some((start, end)))
    }

    /// `first_value_offset`
    fn first_value_offset(&self) -> Option<usize> {
        if !self.is_object || self.count == 0 {
            return Some(self.value_entry_offset(self.count));
        }
        let entry = &self.data()[self.key_entry_offset(self.count - 1)..];
        let length = self.key(self.count - 1)?.len();
        Some(read_offset_or_size(entry, self.is_large) + length)
    }

    /// `has_space`: where a value of `needed` bytes can take the place of the one at `pos`: there, or between its neighbours.
    pub(crate) fn has_space(&self, pos: usize, needed: usize) -> Option<usize> {
        let first_value = self.first_value_offset()?;
        if needed > self.length.checked_sub(first_value)? {
            return None;
        }
        let fits = |start: usize, end: usize| {
            start >= first_value && start <= end && end <= self.length && needed <= end - start
        };
        let own = self.element_offsets(pos)?;
        if let Some((start, end)) = own {
            if start < first_value {
                return None;
            }
            if fits(start, end) {
                return Some(start);
            }
        }
        let mut end = self.length;
        for i in pos + 1..self.count {
            let entry = &self.data()[self.value_entry_offset(i)..];
            if !inlined_type(entry[0], self.is_large) {
                end = read_offset_or_size(&entry[1..], self.is_large);
                if end > self.length {
                    return None;
                }
                break;
            }
        }
        if let Some((start, _)) = own {
            if end < start {
                return None;
            }
            if fits(start, end) {
                return Some(start);
            }
        }
        if !fits(first_value, end) {
            return None;
        }
        let mut start = first_value;
        for i in (0..pos).rev() {
            if let Some((_, before)) = self.element_offsets(i)? {
                start = before;
                break;
            }
        }
        fits(start, end).then_some(start)
    }
}

impl<'a> Value<'a> {
    pub fn is_array(&self) -> bool {
        matches!(self, Value::Container(c) if !c.is_object)
    }

    /// `is_valid`
    pub fn is_valid(&self) -> bool {
        let Value::Container(c) = self else {
            return !matches!(self, Value::Error);
        };
        let mut previous: Option<&[u8]> = None;
        (0..c.count).all(|i| {
            if c.is_object {
                let Some(key) = c.key(i) else {
                    return false;
                };
                if previous.is_some_and(|p| p.len().cmp(&key.len()).then_with(|| p.cmp(key)).is_ge()) {
                    return false;
                }
                previous = Some(key);
            }
            c.element(i).is_valid()
        })
    }

    /// `raw_binary`: the value as a document of its own.
    pub fn raw_binary(&self, buf: &mut Vec<u8>) -> Result<(), JsonError> {
        buf.clear();
        match self {
            Value::Container(c) => {
                buf.push(match (c.is_object, c.is_large) {
                    (true, false) => SMALL_OBJECT,
                    (true, true) => LARGE_OBJECT,
                    (false, false) => SMALL_ARRAY,
                    (false, true) => LARGE_ARRAY,
                });
                buf.extend(c.data());
            }
            Value::String(s) => {
                buf.push(STRING);
                append_variable_length(buf, s.len());
                buf.extend(*s);
            }
            Value::Opaque(tp, s) => {
                buf.push(OPAQUE);
                buf.push(*tp);
                append_variable_length(buf, s.len());
                buf.extend(*s);
            }
            Value::Error => return Err(JsonError::InvalidBinary),
            scalar => {
                let dom = JsonRef::Binary(*scalar).scalar().to_dom();
                return serialize(&dom.ok_or(JsonError::InvalidBinary)?, buf);
            }
        }
        Ok(())
    }

    /// `get_free_space`: the bytes that no part of the document uses any more.
    pub fn free_space(&self) -> Result<usize, JsonError> {
        let Value::Container(c) = self else {
            return Ok(0);
        };
        c.free_space().ok_or(JsonError::InvalidBinary)
    }

    /// `for_each_node`: `f` answers whether to end.
    pub(crate) fn for_each_node(self, f: &mut dyn FnMut(Value<'a>) -> bool) -> bool {
        f(self) || matches!(self, Value::Container(c) if (0..c.count).any(|i| c.element(i).for_each_node(f)))
    }
}

impl Container<'_> {
    fn free_space(&self) -> Option<usize> {
        let mut space = 0;
        if self.is_object {
            let mut next = self.value_entry_offset(self.count);
            for i in 0..self.count {
                let length = self.key(i)?.len();
                let offset = read_offset_or_size(&self.data()[self.key_entry_offset(i)..], self.is_large);
                space += offset.checked_sub(next)?;
                next = offset + length;
            }
        }
        let mut next = self.first_value_offset()?;
        for i in 0..self.count {
            let Some((start, end)) = self.element_offsets(i)? else {
                continue;
            };
            space += start.checked_sub(next)?;
            next = end;
            match self.element(i) {
                Value::Container(c) => space += c.free_space()?,
                Value::Error => return None,
                _ => {}
            }
        }
        Some(space + self.length.checked_sub(next)?)
    }
}
