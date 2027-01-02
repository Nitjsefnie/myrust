// Copyright (c) 2015, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, plugin/x/src/ngs/message_decoder.cc (parse_coded_stream_generic), plugin/x/protocol/encoders/encoding_protobuf.h.

//! The wire format of Protocol Buffers, as much of it as the X protocol has, and the macros that make messages of it.
//!
//! What a client can see of `proto2`: an enum value that nobody knows leaves its field unset, a required field that is missing makes the whole
//! message wrong, a message that comes twice in one field is merged, and text is bytes.

/// `k_max_recursion_limit`
pub const MAX_RECURSION_LIMIT: u32 = 100;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ParseError {
    Malformed,
    TooDeep,
    /// The message has ended before its frame.
    BytesLeft,
}

const VARINT: u32 = 0;
const FIXED64: u32 = 1;
const LENGTH_DELIMITED: u32 = 2;
const START_GROUP: u32 = 3;
const END_GROUP: u32 = 4;
const FIXED32: u32 = 5;

pub struct Reader<'a> {
    left: &'a [u8],
    depth: u32,
}

impl<'a> Reader<'a> {
    pub fn new(data: &'a [u8]) -> Reader<'a> {
        Reader { left: data, depth: 0 }
    }

    pub fn is_empty(&self) -> bool {
        self.left.is_empty()
    }

    /// What was not read yet
    pub fn rest(&self) -> &'a [u8] {
        self.left
    }

    fn take(&mut self, n: usize) -> Result<&'a [u8], ParseError> {
        let (taken, left) = self.left.split_at_checked(n).ok_or(ParseError::Malformed)?;
        self.left = left;
        Ok(taken)
    }

    fn array<const N: usize>(&mut self) -> Result<[u8; N], ParseError> {
        self.take(N)?.try_into().map_err(|_| ParseError::Malformed)
    }

    pub fn varint(&mut self) -> Result<u64, ParseError> {
        let mut value = 0;
        for i in 0..10 {
            let [byte] = self.array()?;
            value |= u64::from(byte & 0x7F) << (7 * i);
            if byte < 0x80 {
                return Ok(value);
            }
        }
        Err(ParseError::Malformed)
    }

    /// The next field of a message; `None` at its end. The outermost one also ends at a tag that is 0 or ends a group.
    pub fn next_field(&mut self) -> Result<Option<(u32, u32)>, ParseError> {
        if self.left.is_empty() {
            return Ok(None);
        }
        let mut ahead = Reader::new(self.left);
        let tag = ahead.varint()? as u32;
        if self.depth == 0 && (tag == 0 || tag & 7 == END_GROUP) {
            self.left = ahead.left;
            return Ok(None);
        }
        self.tag().map(Some)
    }

    /// The number of a field and how its value is written
    pub fn tag(&mut self) -> Result<(u32, u32), ParseError> {
        let tag = u32::try_from(self.varint()?).map_err(|_| ParseError::Malformed)?;
        match tag >> 3 {
            0 => Err(ParseError::Malformed),
            number => Ok((number, tag & 7)),
        }
    }

    fn bytes(&mut self) -> Result<&'a [u8], ParseError> {
        let length = usize::try_from(self.varint()?).map_err(|_| ParseError::Malformed)?;
        self.take(length)
    }

    fn deeper(&self) -> Result<u32, ParseError> {
        match self.depth + 1 {
            depth if depth > MAX_RECURSION_LIMIT => Err(ParseError::TooDeep),
            depth => Ok(depth),
        }
    }

    pub fn nested_message(&mut self) -> Result<Reader<'a>, ParseError> {
        let depth = self.deeper()?;
        let left = self.bytes()?;
        Ok(Reader { left, depth })
    }

    /// A field that the message does not have
    pub fn skip(&mut self, number: u32, wire: u32) -> Result<(), ParseError> {
        match wire {
            VARINT => self.varint().map(drop),
            FIXED64 => self.take(8).map(drop),
            LENGTH_DELIMITED => self.bytes().map(drop),
            FIXED32 => self.take(4).map(drop),
            START_GROUP => {
                let depth = self.depth;
                self.depth = self.deeper()?;
                loop {
                    match self.tag()? {
                        (end, END_GROUP) if end == number => break,
                        (_, END_GROUP) => return Err(ParseError::Malformed),
                        (inner, wire) => self.skip(inner, wire)?,
                    }
                }
                self.depth = depth;
                Ok(())
            }
            _ => Err(ParseError::Malformed),
        }
    }
}

pub fn put_varint(out: &mut Vec<u8>, mut value: u64) {
    while value >= 0x80 {
        out.push(value as u8 | 0x80);
        value >>= 7;
    }
    out.push(value as u8);
}

/// `encode_var_sint64`
pub fn put_zigzag(out: &mut Vec<u8>, value: i64) {
    put_varint(out, (value << 1 ^ value >> 63) as u64);
}

fn put_tag(out: &mut Vec<u8>, number: u32, wire: u32) {
    put_varint(out, (number << 3 | wire).into());
}

/// `encode_field_var_uint64`, `encode_field_enum`
pub fn put_field_varint(out: &mut Vec<u8>, number: u32, value: u64) {
    put_tag(out, number, VARINT);
    put_varint(out, value);
}

/// `encode_field_string`
pub fn put_field_bytes(out: &mut Vec<u8>, number: u32, value: &[u8]) {
    put_tag(out, number, LENGTH_DELIMITED);
    put_varint(out, value.len() as u64);
    out.extend_from_slice(value);
}

/// What a field may hold.
pub trait Value: Default {
    const WIRE: u32;
    /// The fields of a message; `None` for a plain value.
    const FIELDS: Option<fn() -> &'static [FieldInfo]> = None;

    /// Reads a value, for a message into the one that is there. `false`: nobody knows it, and the field stays as it was.
    fn merge(&mut self, r: &mut Reader<'_>) -> Result<bool, ParseError>;
    fn write(&self, out: &mut Vec<u8>);
    /// Every required field is there, in the messages inside too.
    fn is_initialized(&self) -> bool {
        true
    }
}

pub struct FieldInfo {
    pub number: u32,
    pub message: Option<fn() -> &'static [FieldInfo]>,
}

macro_rules! plain_values {
    ($($t:ty: $wire:ident, |$r:ident| $read:expr, |$v:ident, $out:ident| $write:expr;)*) => {$(
        impl Value for $t {
            const WIRE: u32 = $wire;
            fn merge(&mut self, $r: &mut Reader<'_>) -> Result<bool, ParseError> {
                *self = $read;
                Ok(true)
            }
            fn write(&self, $out: &mut Vec<u8>) {
                let $v = self;
                $write
            }
        }
    )*};
}

plain_values! {
    u32: VARINT, |r| r.varint()? as u32, |v, out| put_varint(out, (*v).into());
    u64: VARINT, |r| r.varint()?, |v, out| put_varint(out, *v);
    // `sint64`, the only signed number of the protocol
    i64: VARINT, |r| { let n = r.varint()?; (n >> 1) as i64 ^ -((n & 1) as i64) }, |v, out| put_zigzag(out, *v);
    bool: VARINT, |r| r.varint()? != 0, |v, out| out.push((*v).into());
    f64: FIXED64, |r| f64::from_le_bytes(r.array()?), |v, out| out.extend_from_slice(&v.to_le_bytes());
    f32: FIXED32, |r| f32::from_le_bytes(r.array()?), |v, out| out.extend_from_slice(&v.to_le_bytes());
    Vec<u8>: LENGTH_DELIMITED, |r| r.bytes()?.to_vec(), |v, out| {
        put_varint(out, v.len() as u64);
        out.extend_from_slice(v);
    };
}

pub fn write_field<T: Value>(out: &mut Vec<u8>, number: u32, value: &T) {
    put_tag(out, number, T::WIRE);
    value.write(out);
}

/// `ParseFromCodedStream`
pub fn parse<T: Value + Message>(data: &[u8]) -> Result<T, ParseError> {
    let mut message = T::default();
    let mut reader = Reader::new(data);
    message.merge_fields(&mut reader)?;
    match message.is_initialized() {
        false => Err(ParseError::Malformed),
        true if !reader.is_empty() => Err(ParseError::BytesLeft),
        true => Ok(message),
    }
}

pub trait Message {
    fn merge_fields(&mut self, r: &mut Reader<'_>) -> Result<(), ParseError>;
    fn write_fields(&self, out: &mut Vec<u8>);

    /// `SerializeToString`
    fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::new();
        self.write_fields(&mut out);
        out
    }
}

/// An `enum` of the protocol: `name = number`. The first one is what an unset field reads as.
macro_rules! enumeration {
    ($($(#[$doc:meta])* $Name:ident { $First:ident = $first:literal $(, $Variant:ident = $number:literal)* $(,)? })*) => {$(
        $(#[$doc])*
        #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
        #[allow(clippy::enum_variant_names, reason = "the names of the .proto files")]
        pub enum $Name {
            #[default]
            $First = $first,
            $($Variant = $number,)*
        }

        impl Value for $Name {
            const WIRE: u32 = 0;
            fn merge(&mut self, r: &mut Reader<'_>) -> Result<bool, ParseError> {
                *self = match r.varint()? as i32 {
                    $first => $Name::$First,
                    $($number => $Name::$Variant,)*
                    _ => return Ok(false),
                };
                Ok(true)
            }
            fn write(&self, out: &mut Vec<u8>) {
                put_varint(out, *self as u64);
            }
        }
    )*};
}
pub(crate) use enumeration;

macro_rules! field_type {
    (required $t:ty) => { $t };
    (optional $t:ty) => { Option<$t> };
    (repeated $t:ty) => { Vec<$t> };
}
pub(crate) use field_type;

macro_rules! merge_field {
    (required $number:literal $t:ty, $self:ident.$field:ident, $r:ident) => {
        if $self.$field.merge($r)? {
            $self.has |= 1 << $number;
        }
    };
    (optional $number:literal $t:ty, $self:ident.$field:ident, $r:ident) => {{
        let was_there = $self.$field.is_some();
        let mut value = $self.$field.take().unwrap_or_default();
        if value.merge($r)? || was_there {
            $self.$field = Some(value);
        }
    }};
    (repeated $number:literal $t:ty, $self:ident.$field:ident, $r:ident) => {{
        let mut value = <$t>::default();
        if value.merge($r)? {
            $self.$field.push(value);
        }
    }};
}
pub(crate) use merge_field;

macro_rules! field_is_initialized {
    (required $number:literal, $self:ident.$field:ident) => {
        $self.has & 1 << $number != 0 && $self.$field.is_initialized()
    };
    ($label:ident $number:literal, $self:ident.$field:ident) => {
        $self.$field.iter().all(|value| value.is_initialized())
    };
}
pub(crate) use field_is_initialized;

macro_rules! write_field_of {
    (required $number:literal, $self:ident.$field:ident, $out:ident) => {
        write_field($out, $number, &$self.$field)
    };
    ($label:ident $number:literal, $self:ident.$field:ident, $out:ident) => {
        $self.$field.iter().for_each(|value| write_field($out, $number, value))
    };
}
pub(crate) use write_field_of;

/// A `message` of the protocol, its fields with their numbers as the `.proto` file has them.
macro_rules! messages {
    ($($(#[$doc:meta])* $Name:ident { $($number:literal: $label:ident $field:ident: $t:ty,)* })*) => {$(
        $(#[$doc])*
        #[derive(Clone, Debug, Default, PartialEq)]
        pub struct $Name {
            $(pub $field: field_type!($label $t),)*
            /// The required fields that came, by their numbers
            pub(crate) has: u32,
        }

        impl Message for $Name {
            fn merge_fields(&mut self, r: &mut Reader<'_>) -> Result<(), ParseError> {
                while let Some((number, wire)) = r.next_field()? {
                    match number {
                        $($number if wire == <$t as Value>::WIRE => merge_field!($label $number $t, self.$field, r),)*
                        _ => r.skip(number, wire)?,
                    }
                }
                Ok(())
            }

            fn write_fields(&self, out: &mut Vec<u8>) {
                let _ = &out;
                $(write_field_of!($label $number, self.$field, out);)*
            }
        }

        impl Value for $Name {
            const WIRE: u32 = 2;
            const FIELDS: Option<fn() -> &'static [FieldInfo]> = Some(|| {
                static FIELDS: &[FieldInfo] = &[$(FieldInfo {
                    number: $number,
                    message: <$t as Value>::FIELDS,
                },)*];
                FIELDS
            });

            fn merge(&mut self, r: &mut Reader<'_>) -> Result<bool, ParseError> {
                self.merge_fields(&mut r.nested_message()?)?;
                Ok(true)
            }

            fn write(&self, out: &mut Vec<u8>) {
                let bytes = self.to_bytes();
                put_varint(out, bytes.len() as u64);
                out.extend_from_slice(&bytes);
            }

            fn is_initialized(&self) -> bool {
                true $(&& field_is_initialized!($label $number, self.$field))*
            }
        }
    )*};
}
pub(crate) use messages;
