// Copyright (c) 2015, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/dd/impl/sdi.cc, sql/dd/impl/sdi_impl.h, mysys/base64.cc.

//! The serialized form of an object (SDI), as MySQL stores it in tablespaces and in `.sdi` files.
//!
//! `dd_object!` makes the structure of an object and both directions of its JSON from one list of members. A member that
//! has no key of its own in MySQL's text stands behind `hidden`.

use crate::object_id::{INVALID_OBJECT_ID, ObjectId, TablespaceId};
use crate::properties::Properties;
use crate::rj::{Json, Writer};
use crate::string_type::Strings;

/// `MYSQL_VERSION_ID`, `Dictionary_impl::get_target_dd_version`, `SDI_VERSION`
pub const MYSQL_VERSION_ID: u32 = 90704;
pub const DD_VERSION: u32 = 90200;
pub const SDI_VERSION: u64 = 80019;

/// `Sdi_wcontext`, `Sdi_rcontext`: the text names a tablespace where the object has its number.
pub trait SdiContext {
    fn tablespace_name(&self, id: ObjectId) -> Option<String>;
    fn tablespace_id(&self, name: &str) -> Option<ObjectId>;
}

/// Without a dictionary: every tablespace is unknown.
pub struct NoTablespaces;
impl SdiContext for NoTablespaces {
    fn tablespace_name(&self, _: ObjectId) -> Option<String> {
        None
    }
    fn tablespace_id(&self, _: &str) -> Option<ObjectId> {
        None
    }
}

/// What a member of an object is in the text.
pub trait SdiField: Sized {
    fn write(&self, key: &str, w: &mut Writer, ctx: &dyn SdiContext);
    /// `None` when it is missing or of another type.
    fn read(from: &Json, key: &str, ctx: &dyn SdiContext) -> Option<Self>;
    /// Adds the strings that it has in memory.
    fn add_strings(&self, _: &mut Strings) {}
}

/// An object in a list of another.
pub trait SdiObject: Sized {
    fn serialize(&self, w: &mut Writer, ctx: &dyn SdiContext);
    fn deserialize(from: &Json, ctx: &dyn SdiContext) -> Option<Self>;
    fn add_strings(&self, to: &mut Strings);
}

impl SdiField for bool {
    fn write(&self, key: &str, w: &mut Writer, _: &dyn SdiContext) {
        w.key(key);
        w.bool(*self);
    }
    fn read(from: &Json, key: &str, _: &dyn SdiContext) -> Option<bool> {
        match from.get(key)? {
            Json::Bool(v) => Some(*v),
            _ => None,
        }
    }
}

impl SdiField for u64 {
    fn write(&self, key: &str, w: &mut Writer, _: &dyn SdiContext) {
        w.key(key);
        w.uint(*self);
    }
    fn read(from: &Json, key: &str, _: &dyn SdiContext) -> Option<u64> {
        from.get(key)?.as_u64()
    }
}

impl SdiField for i64 {
    fn write(&self, key: &str, w: &mut Writer, _: &dyn SdiContext) {
        w.key(key);
        w.int(*self);
    }
    fn read(from: &Json, key: &str, _: &dyn SdiContext) -> Option<i64> {
        match from.get(key)? {
            Json::Int(v) => Some(*v),
            v => v.as_u64()?.try_into().ok(),
        }
    }
}

impl SdiField for u32 {
    fn write(&self, key: &str, w: &mut Writer, ctx: &dyn SdiContext) {
        u64::from(*self).write(key, w, ctx);
    }
    fn read(from: &Json, key: &str, ctx: &dyn SdiContext) -> Option<u32> {
        u64::read(from, key, ctx)?.try_into().ok()
    }
}

impl SdiField for String {
    fn write(&self, key: &str, w: &mut Writer, _: &dyn SdiContext) {
        w.key(key);
        w.string(self.as_bytes());
    }
    fn read(from: &Json, key: &str, _: &dyn SdiContext) -> Option<String> {
        String::from_utf8(from.get(key)?.as_bytes()?.to_vec()).ok()
    }
    fn add_strings(&self, to: &mut Strings) {
        to.add(self.len());
    }
}

/// `write_binary`: bytes in base64.
impl SdiField for Vec<u8> {
    fn write(&self, key: &str, w: &mut Writer, _: &dyn SdiContext) {
        w.key(key);
        w.string(&base64_encode(self));
    }
    fn read(from: &Json, key: &str, _: &dyn SdiContext) -> Option<Vec<u8>> {
        base64_decode(from.get(key)?.as_bytes()?)
    }
    fn add_strings(&self, to: &mut Strings) {
        to.add(self.len());
    }
}

impl SdiField for Properties {
    fn write(&self, key: &str, w: &mut Writer, ctx: &dyn SdiContext) {
        self.raw_string().write(key, w, ctx);
    }
    fn read(from: &Json, key: &str, ctx: &dyn SdiContext) -> Option<Properties> {
        Properties::parse(&String::read(from, key, ctx)?)
    }
    fn add_strings(&self, to: &mut Strings) {
        self.texts().for_each(|text| to.add(text.len()));
    }
}

/// `serialize_tablespace_ref`
impl SdiField for TablespaceId {
    fn write(&self, key: &str, w: &mut Writer, ctx: &dyn SdiContext) {
        // A table that has a file of its own names none.
        if self.0 != INVALID_OBJECT_ID
            && let Some(name) = ctx.tablespace_name(self.0)
        {
            name.write(key, w, ctx);
        }
    }
    fn read(from: &Json, key: &str, ctx: &dyn SdiContext) -> Option<TablespaceId> {
        let id = match from.get(key) {
            None => None,
            Some(name) => ctx.tablespace_id(std::str::from_utf8(name.as_bytes()?).ok()?),
        };
        Some(TablespaceId(id.unwrap_or(INVALID_OBJECT_ID)))
    }
}

impl<T: SdiObject> SdiField for Vec<T> {
    fn write(&self, key: &str, w: &mut Writer, ctx: &dyn SdiContext) {
        w.key(key);
        w.start_array();
        self.iter().for_each(|v| v.serialize(w, ctx));
        w.end_array();
    }
    fn read(from: &Json, key: &str, ctx: &dyn SdiContext) -> Option<Vec<T>> {
        match from.get(key)? {
            Json::Array(items) => items.iter().map(|v| T::deserialize(v, ctx)).collect(),
            _ => None,
        }
    }
    fn add_strings(&self, to: &mut Strings) {
        self.iter().for_each(|v| v.add_strings(to));
    }
}

const BASE64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// `base64_encode`: a new line after each 76 characters that others follow.
pub fn base64_encode(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len().div_ceil(3) * 4);
    let mut len = 0;
    for chunk in bytes.chunks(3) {
        if len == 76 {
            len = 0;
            out.push(b'\n');
        }
        let n = chunk
            .iter()
            .enumerate()
            .fold(0, |n, (i, &b)| n | u32::from(b) << (16 - 8 * i));
        for i in 0..4 {
            let digit = BASE64[(n >> (18 - 6 * i)) as usize & 63];
            out.push(if i <= chunk.len() { digit } else { b'=' });
        }
        len += 4;
    }
    out
}

/// `base64_decode`
pub fn base64_decode(text: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(text.len() / 4 * 3);
    let (mut bits, mut count, mut padding) = (0u32, 0, 0);
    for &c in text.iter().filter(|c| !c.is_ascii_whitespace()) {
        let value = match c {
            b'=' if count >= 2 => {
                padding += 1;
                0
            }
            _ if padding > 0 => return None,
            c => BASE64.iter().position(|&d| d == c)? as u32,
        };
        bits = bits << 6 | value;
        count += 1;
        if count == 4 {
            out.extend_from_slice(&bits.to_be_bytes()[1..]);
            (bits, count) = (0, 0);
        }
    }
    out.truncate(out.len().checked_sub(padding)?);
    (count == 0).then_some(out)
}

/// `generic_serialize`; `dd_object_type` is `Table` or `Tablespace` in MySQL's files, and any other object in ours.
pub fn serialize<T: SdiObject>(dd_object_type: &str, object: &T, ctx: &dyn SdiContext) -> Vec<u8> {
    let mut w = Writer::default();
    w.start_object();
    MYSQL_VERSION_ID.write("mysqld_version_id", &mut w, ctx);
    DD_VERSION.write("dd_version", &mut w, ctx);
    SDI_VERSION.write("sdi_version", &mut w, ctx);
    w.key("dd_object_type");
    w.string(dd_object_type.as_bytes());
    w.key("dd_object");
    object.serialize(&mut w, ctx);
    w.end_object();
    w.into_bytes()
}

/// Why a text is not taken: `CheckDefaultCompatibility`, or it is no SDI of such an object.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SdiError {
    Invalid,
    /// Each with the number in the text.
    MysqldVersion(u64),
    DdVersion(u64),
    SdiVersion(u64),
}

pub fn deserialize<T: SdiObject>(dd_object_type: &str, sdi: &[u8], ctx: &dyn SdiContext) -> Result<T, SdiError> {
    let doc = Json::parse(sdi).ok_or(SdiError::Invalid)?;
    let number = |key: &str| doc.get(key).and_then(Json::as_u64).ok_or(SdiError::Invalid);
    let mysqld = number("mysqld_version_id")?;
    if mysqld > MYSQL_VERSION_ID.into() {
        return Err(SdiError::MysqldVersion(mysqld));
    }
    let dd = number("dd_version")?;
    if dd != DD_VERSION.into() {
        return Err(SdiError::DdVersion(dd));
    }
    let version = number("sdi_version")?;
    if version != SDI_VERSION {
        return Err(SdiError::SdiVersion(version));
    }
    let of_type = doc.get("dd_object_type").and_then(Json::as_bytes) == Some(dd_object_type.as_bytes());
    let object = doc.get("dd_object").filter(|_| of_type).ok_or(SdiError::Invalid)?;
    T::deserialize(object, ctx).ok_or(SdiError::Invalid)
}

/// An enumeration of the dictionary; it is its number in the text.
macro_rules! dd_enum {
    ($(#[$m:meta])* $name:ident { $first:ident = $n:literal $(, $rest:ident)* } default $default:ident) => {
        $(#[$m])*
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
        pub enum $name { $first = $n $(, $rest)* }

        impl Default for $name {
            fn default() -> Self {
                $name::$default
            }
        }

        impl $name {
            pub fn from_number(n: u64) -> Option<$name> {
                [$name::$first $(, $name::$rest)*].into_iter().find(|v| *v as u64 == n)
            }
        }

        impl $crate::raw_table::DdEnum for $name {
            fn number(self) -> u64 {
                self as u64
            }
            fn of_number(n: u64) -> Option<$name> {
                $name::from_number(n)
            }
        }

        impl $crate::sdi::SdiField for $name {
            fn write(&self, key: &str, w: &mut $crate::rj::Writer, ctx: &dyn $crate::sdi::SdiContext) {
                (*self as u64).write(key, w, ctx);
            }
            fn read(from: &$crate::rj::Json, key: &str, ctx: &dyn $crate::sdi::SdiContext) -> Option<Self> {
                $name::from_number(<u64 as $crate::sdi::SdiField>::read(from, key, ctx)?)
            }
        }
    };
}
pub(crate) use dd_enum;

/// `NAME: TYPE = DEFAULT, "KEY";` for each member, in the order of the text.
macro_rules! dd_object {
    (
        $(#[$m:meta])* $name:ident {
            $($(#[$fm:meta])* $f:ident: $t:ty = $d:expr, $key:literal;)*
        }
        $(hidden { $($(#[$hm:meta])* $h:ident: $ht:ty = $hd:expr;)* })?
    ) => {
        $(#[$m])*
        #[derive(Clone, Debug, PartialEq)]
        pub struct $name {
            $($(#[$fm])* pub $f: $t,)*
            $($($(#[$hm])* pub $h: $ht,)*)?
        }

        impl Default for $name {
            fn default() -> Self {
                $name { $($f: $d,)* $($($h: $hd,)*)? }
            }
        }

        impl $crate::sdi::SdiObject for $name {
            fn serialize(&self, w: &mut $crate::rj::Writer, ctx: &dyn $crate::sdi::SdiContext) {
                w.start_object();
                $($crate::sdi::SdiField::write(&self.$f, $key, w, ctx);)*
                w.end_object();
            }
            fn deserialize(from: &$crate::rj::Json, ctx: &dyn $crate::sdi::SdiContext) -> Option<Self> {
                Some($name {
                    $($f: $crate::sdi::SdiField::read(from, $key, ctx)?,)*
                    $($($h: $hd,)*)?
                })
            }
            fn add_strings(&self, to: &mut $crate::string_type::Strings) {
                $($crate::sdi::SdiField::add_strings(&self.$f, to);)*
            }
        }
    };
}
pub(crate) use dd_object;
