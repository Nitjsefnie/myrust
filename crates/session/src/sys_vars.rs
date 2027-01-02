// Copyright (c) 2002, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/sys_vars.h, sql/set_var.h, sql/sql_plugin_var.h.

//! What a system variable is: `SysVar` describes it, `sys_vars!` makes from one definition its description and the typed
//! place of its value. A session's value is a field of `SystemVariables`, the global one of a variable without a session
//! value a cell of `GLOBAL`; for a variable with both, the global one is the field of `global_system_variables()`.

use crate::charset::CollationId;
use crate::sql_locale::MY_LOCALES;
use crate::sys_str::{Str, SysStr};
use crate::system_variables::SystemVariables;
use std::borrow::Cow;
use std::sync::RwLock;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicI64, AtomicU32, AtomicU64, Ordering::Relaxed};

pub const LONG_TIMEOUT: u64 = 3600 * 24 * 365;
pub const IO_SIZE: u64 = 4096;
pub const HA_POS_ERROR: u64 = u64::MAX;

/// The value of a variable as it is stored: an enumeration as its index, a set as its bits, a character set as its number.
#[derive(Clone, Debug, PartialEq)]
pub enum Value {
    Null,
    Bool(bool),
    Int(i64),
    Uint(u64),
    Double(f64),
    Str(Str),
}

impl Value {
    pub fn as_u64(&self) -> u64 {
        match *self {
            Value::Bool(v) => v.into(),
            Value::Int(v) => v as u64,
            Value::Uint(v) => v,
            Value::Double(v) => v as u64,
            Value::Null | Value::Str(_) => 0,
        }
    }

    pub fn as_f64(&self) -> f64 {
        match *self {
            Value::Double(v) => v,
            Value::Int(v) => v as f64,
            _ => self.as_u64() as f64,
        }
    }

    pub fn as_bytes(&self) -> Option<&[u8]> {
        match self {
            Value::Str(s) => Some(s),
            _ => None,
        }
    }
}

/// How a type is held in a field, and turned into a `Value` and back.
pub trait Field {
    fn get(&self) -> Value;
    fn put(&mut self, value: &Value);
}

/// A global value that every thread reads without a lock, text excepted.
macro_rules! field_and_cell {
    ($($cell:ident($atomic:ty): $ty:ty, $variant:ident;)*) => {$(
        #[derive(Debug)]
        pub struct $cell($atomic);
        impl $cell {
            pub const fn new(value: $ty) -> $cell {
                $cell(<$atomic>::new(value))
            }
            pub fn get(&self) -> $ty {
                self.0.load(Relaxed)
            }
            pub fn set(&self, value: $ty) {
                self.0.store(value, Relaxed)
            }
        }
        impl Field for $ty {
            fn get(&self) -> Value {
                Value::$variant((*self).into())
            }
            fn put(&mut self, value: &Value) {
                *self = field_and_cell!(@from $variant, value) as $ty;
            }
        }
    )*};
    (@from Bool, $v:ident) => { ($v.as_u64() != 0) };
    (@from $variant:ident, $v:ident) => { $v.as_u64() };
}
field_and_cell! {
    CellBool(AtomicBool): bool, Bool;
    CellU32(AtomicU32): u32, Uint;
    CellU64(AtomicU64): u64, Uint;
    CellI32(AtomicI32): i32, Int;
    CellI64(AtomicI64): i64, Int;
}

#[derive(Debug)]
pub struct CellF64(AtomicU64);
impl CellF64 {
    pub const fn new(value: f64) -> CellF64 {
        CellF64(AtomicU64::new(value.to_bits()))
    }
    pub fn get(&self) -> f64 {
        f64::from_bits(self.0.load(Relaxed))
    }
    pub fn set(&self, value: f64) {
        self.0.store(value.to_bits(), Relaxed)
    }
}

#[derive(Debug)]
pub struct CellStr(RwLock<SysStr>);
impl CellStr {
    pub const fn new(value: SysStr) -> CellStr {
        CellStr(RwLock::new(value))
    }
    pub fn get(&self) -> SysStr {
        self.0.read().unwrap_or_else(|e| e.into_inner()).clone()
    }
    pub fn set(&self, value: SysStr) {
        *self.0.write().unwrap_or_else(|e| e.into_inner()) = value;
    }
}

impl Field for f64 {
    fn get(&self) -> Value {
        Value::Double(*self)
    }
    fn put(&mut self, value: &Value) {
        *self = value.as_f64();
    }
}

impl Field for SysStr {
    fn get(&self) -> Value {
        self.clone().map_or(Value::Null, Value::Str)
    }
    fn put(&mut self, value: &Value) {
        *self = match value {
            Value::Str(s) => Some(s.clone()),
            _ => None,
        };
    }
}

impl Field for CollationId {
    fn get(&self) -> Value {
        Value::Uint(self.0.into())
    }
    fn put(&mut self, value: &Value) {
        self.0 = value.as_u64() as u16;
    }
}

pub type Names = &'static [&'static str];

/// The class of a variable with what the class needs: `Sys_var_ulong`, `Sys_var_enum`, …
#[derive(Clone, Copy, Debug)]
pub enum Kind {
    Bool(),
    /// Least and greatest value, block size.
    Int(i64, i64, u64),
    Uint(u64, u64, u64),
    Long(i64, i64, u64),
    Ulong(u64, u64, u64),
    Longlong(i64, i64, u64),
    Ulonglong(u64, u64, u64),
    Double(f64, f64),
    Str(),
    Enum(Names),
    /// `Sys_var_multi_enum`: further names on the command line and in SET.
    MultiEnum(Names, &'static [(&'static str, u64)]),
    Set(Names),
    /// The last name is "default".
    Flagset(Names),
    /// A bit of `option_bits`; `true`: the variable is ON when the bit is not set.
    Bit(u64, bool),
    /// A character set, held as its collation and shown as the character set.
    Csname(),
    Collation(),
    Locale(),
    /// `have_…`: YES, NO, DISABLED
    Have(),
    /// A storage engine by name.
    Engine(),
    TimeZone(),
    /// `gtid_next` and the sets of GTIDs: text that a higher crate understands.
    Gtid(),
    /// An option that takes no value (`GET_NO_ARG`).
    NoValue(),
}

pub const HAVE_NAMES: Names = &["YES", "NO", "DISABLED"];

/// For each class: the type of its field and of its global cell. The functions put a definition's default into a constant.
pub mod kinds {
    use super::*;
    pub trait KindType {
        type Ty: Field;
        type Cell;
    }
    macro_rules! kinds {
        ($($name:ident: $ty:ty, $cell:ident, $variant:ident;)*) => {$(
            pub struct $name;
            impl KindType for $name {
                type Ty = $ty;
                type Cell = $cell;
            }
            impl $name {
                pub const fn ty(v: $ty) -> $ty { v }
                pub const fn cell(v: $ty) -> $cell { $cell::new(v) }
                pub const fn value(v: $ty) -> Value { Value::$variant(v as _) }
            }
        )*};
    }
    kinds! {
        Bool: bool, CellBool, Bool;
        Int: i32, CellI32, Int;
        Uint: u32, CellU32, Uint;
        Long: i64, CellI64, Int;
        Longlong: i64, CellI64, Int;
        Ulong: u64, CellU64, Uint;
        Ulonglong: u64, CellU64, Uint;
        Double: f64, CellF64, Double;
        Enum: u64, CellU64, Uint;
        MultiEnum: u64, CellU64, Uint;
        Set: u64, CellU64, Uint;
        Flagset: u64, CellU64, Uint;
        Have: u64, CellU64, Uint;
        Locale: u64, CellU64, Uint;
        Bit: bool, CellBool, Bool;
        NoValue: bool, CellBool, Bool;
    }
    macro_rules! strings {
        ($($name:ident)*) => {$(
            pub struct $name;
            impl KindType for $name {
                type Ty = SysStr;
                type Cell = CellStr;
            }
            impl $name {
                pub const fn ty(v: Option<&'static str>) -> SysStr {
                    match v {
                        Some(s) => Some(super::Str::Static(s)),
                        None => None,
                    }
                }
                pub const fn cell(v: Option<&'static str>) -> CellStr { CellStr::new(Self::ty(v)) }
                pub const fn value(v: Option<&'static str>) -> Value {
                    match v {
                        Some(s) => Value::Str(super::Str::Static(s)),
                        None => Value::Null,
                    }
                }
            }
        )*};
    }
    strings! { Str Engine TimeZone Gtid }
    macro_rules! charsets {
        ($($name:ident)*) => {$(
            pub struct $name;
            impl KindType for $name {
                type Ty = CollationId;
                type Cell = CellU64;
            }
            impl $name {
                pub const fn ty(v: CollationId) -> CollationId { v }
                pub const fn value(v: CollationId) -> Value { Value::Uint(v.0 as u64) }
            }
        )*};
    }
    charsets! { Csname Collation }
}

pub const GLOBAL_SCOPE: u32 = 0x0001;
pub const SESSION_SCOPE: u32 = 0x0002;
pub const ONLY_SESSION: u32 = 0x0004;
pub const READONLY: u32 = 0x0400;
pub const INVISIBLE: u32 = 0x1000;
pub const TRI_LEVEL: u32 = 0x2000;
pub const NOTPERSIST: u32 = 0x4000;
pub const HINT_UPDATEABLE: u32 = 0x8000;
pub const PERSIST_AS_READ_ONLY: u32 = 0x10000;
pub const SENSITIVE: u32 = 0x20000;
/// Beyond MySQL's flags, which hold these in other members.
const IN_BINLOG: u32 = 1 << 24;
const EARLY: u32 = 1 << 25;
const OS_CHARSET: u32 = 1 << 26;
const NO_SYSVAR: u32 = 1 << 27;
const NO_CELL: u32 = 1 << 28;
/// Set by the macro when the definition says neither: the section decides.
const SCOPES: u32 = GLOBAL_SCOPE | SESSION_SCOPE | ONLY_SESSION;

/// `get_opt_arg_type`
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ArgType {
    NoArg,
    OptArg,
    ReqArg,
}

/// The part of a definition that most variables leave out. `check` and `update` are the names of MySQL's functions, which
/// `sys_vars_hooks` finds: some are here, others a higher crate brings.
#[derive(Clone, Copy, Debug)]
pub struct Props {
    pub flags: u32,
    pub cmd: Option<ArgType>,
    pub short: u8,
    pub check: Option<&'static str>,
    pub update: Option<&'static str>,
    /// Empty: deprecated without a replacement.
    pub deprecated: Option<&'static str>,
    /// Empty: the server's own.
    pub plugin: &'static str,
}

pub const P: Props = Props {
    flags: 0,
    cmd: None,
    short: 0,
    check: None,
    update: None,
    deprecated: None,
    plugin: "",
};

macro_rules! props {
    ($($method:ident: $flag:expr;)*) => {$(
        pub const fn $method(mut self) -> Props {
            self.flags |= $flag;
            self
        }
    )*};
}
impl Props {
    props! {
        session_only: ONLY_SESSION;
        global_only: GLOBAL_SCOPE;
        read_only: READONLY;
        invisible: INVISIBLE;
        trilevel: TRI_LEVEL;
        non_persist: NOTPERSIST;
        hint: HINT_UPDATEABLE;
        persist_read_only: PERSIST_AS_READ_ONLY;
        binlog: IN_BINLOG;
        early: EARLY;
        os_charset: OS_CHARSET;
        no_sysvar: NO_SYSVAR | INVISIBLE;
        no_value: NO_CELL;
    }
    pub const fn cmd(mut self, arg: ArgType) -> Props {
        self.cmd = Some(arg);
        self
    }
    pub const fn short(mut self, letter: u8) -> Props {
        self.short = letter;
        self
    }
    pub const fn check(mut self, name: &'static str) -> Props {
        self.check = Some(name);
        self
    }
    pub const fn update(mut self, name: &'static str) -> Props {
        self.update = Some(name);
        self
    }
    pub const fn deprecated(mut self, instead: &'static str) -> Props {
        self.deprecated = Some(instead);
        self
    }
    pub const fn plugin(mut self, name: &'static str) -> Props {
        self.plugin = name;
        self
    }
    /// The scope of the section, unless the definition names one.
    pub const fn scope(mut self, scope: u32) -> Props {
        if self.flags & SCOPES == 0 {
            self.flags |= scope;
        }
        self
    }
}

/// Where the value is.
#[derive(Clone, Copy)]
pub enum Access {
    Session {
        get: fn(&SystemVariables) -> Value,
        put: fn(&mut SystemVariables, &Value),
    },
    Global {
        get: fn() -> Value,
        put: fn(&Value),
    },
    /// Computed from the session or the server: `sys_vars_hooks` reads it.
    Special,
}

/// `sys_var`: the description of one variable.
#[derive(Clone)]
pub struct SysVar {
    pub name: &'static str,
    pub comment: Cow<'static, str>,
    pub kind: Kind,
    pub default: Value,
    pub props: Props,
    pub access: Access,
    /// `Sys_var_deprecated_alias`: the variable it is another name of.
    pub alias_of: Option<&'static str>,
}

/// `performance_schema.variables_metadata.DATA_TYPE`
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DataType {
    Integer,
    Numeric,
    String,
    Enumeration,
    Boolean,
    Set,
}

impl SysVar {
    fn has(&self, flag: u32) -> bool {
        self.props.flags & flag != 0
    }
    /// It has a global value and no other.
    pub fn is_global(&self) -> bool {
        self.has(GLOBAL_SCOPE)
    }
    pub fn is_session_only(&self) -> bool {
        self.has(ONLY_SESSION)
    }
    pub fn is_readonly(&self) -> bool {
        self.has(READONLY)
    }
    pub fn not_visible(&self) -> bool {
        self.has(INVISIBLE)
    }
    pub fn is_trilevel(&self) -> bool {
        self.has(TRI_LEVEL)
    }
    pub fn is_non_persistent(&self) -> bool {
        self.has(NOTPERSIST)
    }
    pub fn is_persist_readonly(&self) -> bool {
        self.has(PERSIST_AS_READ_ONLY)
    }
    pub fn is_sensitive(&self) -> bool {
        self.has(SENSITIVE)
    }
    pub fn is_hint_updateable(&self) -> bool {
        self.has(HINT_UPDATEABLE)
    }
    pub fn is_written_to_binlog(&self) -> bool {
        self.has(IN_BINLOG)
    }
    pub fn is_parse_early(&self) -> bool {
        self.has(EARLY)
    }
    /// A plugin's option that is no variable.
    pub fn is_option_only(&self) -> bool {
        self.has(NO_SYSVAR)
    }
    /// An option whose value goes elsewhere than into `OPT`: it may be given several times, or does something at once.
    pub fn has_no_place(&self) -> bool {
        self.has(NO_CELL)
    }
    /// Its text is in `character_set_filesystem`.
    pub fn is_os_charset(&self) -> bool {
        self.has(OS_CHARSET)
    }

    pub fn data_type(&self) -> DataType {
        match self.kind {
            Kind::Bool() | Kind::Bit(..) => DataType::Boolean,
            Kind::Double(..) => DataType::Numeric,
            // A plugin's are text to the performance schema.
            Kind::Enum(_) | Kind::Set(_) if !self.props.plugin.is_empty() => DataType::String,
            Kind::Enum(_) => DataType::Enumeration,
            Kind::Set(_) | Kind::Flagset(_) => DataType::Set,
            Kind::Int(..)
            | Kind::Uint(..)
            | Kind::Long(..)
            | Kind::Ulong(..)
            | Kind::Longlong(..)
            | Kind::Ulonglong(..) => DataType::Integer,
            _ => DataType::String,
        }
    }

    /// Least and greatest value, after the constructor of `Sys_var_integer` has put them on whole blocks.
    /// A plugin's variable has its limits as they stand.
    pub fn range(&self) -> Option<(Value, Value)> {
        let own = self.props.plugin.is_empty();
        Some(match self.kind {
            Kind::Int(min, max, _) | Kind::Long(min, max, _) | Kind::Longlong(min, max, _) if !own => {
                (Value::Int(min), Value::Int(max))
            }
            Kind::Uint(min, max, _) | Kind::Ulong(min, max, _) | Kind::Ulonglong(min, max, _) if !own => {
                (Value::Uint(min), Value::Uint(max))
            }
            Kind::Int(min, max, b) | Kind::Long(min, max, b) | Kind::Longlong(min, max, b) => {
                let b = b as i64;
                let up = if min % b != 0 { min + b - min % b } else { min };
                (Value::Int(up), Value::Int(max - max % b))
            }
            Kind::Uint(min, max, b) | Kind::Ulong(min, max, b) | Kind::Ulonglong(min, max, b) => {
                (Value::Uint(min.next_multiple_of(b)), Value::Uint(max - max % b))
            }
            Kind::Double(min, max) => (Value::Double(min), Value::Double(max)),
            _ => return None,
        })
    }

    /// `MIN_VALUE` and `MAX_VALUE` in the performance schema, which prints a floating-point limit of the server as the
    /// integer that its bits are, and one of a plugin without its fraction.
    pub fn range_text(&self) -> Option<(String, String)> {
        let text = |v: Value| match v {
            Value::Double(d) if self.props.plugin.is_empty() => (d.to_bits() as i64).to_string(),
            Value::Double(d) => (d as i64).to_string(),
            v => String::from_utf8_lossy(&self.to_text(v)).into_owned(),
        };
        self.range().map(|(min, max)| (text(min), text(max)))
    }

    pub fn block_size(&self) -> u64 {
        match self.kind {
            Kind::Int(_, _, b) | Kind::Long(_, _, b) | Kind::Longlong(_, _, b) => b,
            Kind::Uint(_, _, b) | Kind::Ulong(_, _, b) | Kind::Ulonglong(_, _, b) => b,
            _ => 1,
        }
    }

    /// The names of the values of an enumeration or a set.
    pub fn typelib(&self) -> Option<Names> {
        match self.kind {
            Kind::Enum(n) | Kind::MultiEnum(n, _) | Kind::Set(n) | Kind::Flagset(n) => Some(n),
            Kind::Have() => Some(HAVE_NAMES),
            Kind::Bool() | Kind::Bit(..) => Some(&["OFF", "ON"]),
            _ => None,
        }
    }

    /// Reads the bit out of `option_bits`, for a variable that is one.
    pub(crate) fn unpack(&self, raw: Value) -> Value {
        match self.kind {
            Kind::Bit(mask, reverse) => Value::Bool((raw.as_u64() & mask != 0) != reverse),
            _ => raw,
        }
    }

    /// The value as an expression sees it (`Item_func_get_system_var`): an enumeration, a set or a character set is text.
    pub fn to_sql(&self, raw: Value) -> Value {
        if matches!(raw, Value::Null) {
            return raw;
        }
        let n = raw.as_u64();
        let name = |s: Option<&'static str>| s.map_or(Value::Null, |s| Value::Str(Str::Static(s)));
        match self.kind {
            Kind::Enum(names) | Kind::MultiEnum(names, _) => name(names.get(n as usize).copied()),
            Kind::Have() => name(HAVE_NAMES.get(n as usize).copied()),
            Kind::Csname() => name(CollationId(n as u16).get().map(|c| c.csname)),
            Kind::Collation() => name(CollationId(n as u16).get().map(|c| c.m_coll_name)),
            Kind::Locale() => name(MY_LOCALES.get(n as usize).map(|l| l.name)),
            Kind::Set(names) => Value::Str(set_to_string(n, names).as_bytes().into()),
            Kind::Flagset(names) => Value::Str(flagset_to_string(n, names).as_bytes().into()),
            _ => raw,
        }
    }

    /// The text in `SHOW VARIABLES` and in the performance schema (`get_one_variable`); NULL is empty there.
    pub fn to_text(&self, raw: Value) -> Vec<u8> {
        match self.to_sql(raw) {
            Value::Null => Vec::new(),
            Value::Bool(v) => if v { "ON" } else { "OFF" }.into(),
            Value::Int(v) => v.to_string().into_bytes(),
            Value::Uint(v) => v.to_string().into_bytes(),
            // SHOW_DOUBLE: my_fcvt(value, 6)
            Value::Double(v) => {
                let mut text = [0; mysys::dtoa::FLOATING_POINT_BUFFER];
                let (len, _) = mysys::dtoa::my_fcvt(v, 6, &mut text);
                text[..len].to_vec()
            }
            Value::Str(s) => s.to_vec(),
        }
    }
}

/// `set_to_string`
pub fn set_to_string(set: u64, names: Names) -> String {
    let on: Vec<&str> = names
        .iter()
        .enumerate()
        .filter(|(i, _)| set >> i & 1 != 0)
        .map(|(_, n)| *n)
        .collect();
    on.join(",")
}

/// `flagset_to_string`
pub fn flagset_to_string(set: u64, names: Names) -> String {
    let flags = names[..names.len() - 1].iter().enumerate();
    let all: Vec<String> = flags
        .map(|(i, n)| format!("{n}={}", if set >> i & 1 != 0 { "on" } else { "off" }))
        .collect();
    all.join(",")
}

/// The global variables of a component or plugin that INSTALL brings: a struct with their cells, its only value, and the definitions for
/// `system_variables::add_loadable`. `$prefix` stands before each name.
#[macro_export]
macro_rules! loadable_variables {
    ($Vars:ident, $values:ident, $definitions:ident, $owner:literal, $prefix:literal;
     $($g:ident: $gk:ident($($ga:expr),*) = $gd:expr, $gp:expr, $gc:expr;)*) => {
        pub struct $Vars {
            $(pub $g: <$crate::sys_vars::kinds::$gk as $crate::sys_vars::kinds::KindType>::Cell,)*
        }
        pub static $values: $Vars = $Vars { $($g: $crate::sys_vars::kinds::$gk::cell($gd),)* };
        pub static $definitions: &[$crate::sys_vars::SysVar] = &[$($crate::sys_vars::SysVar {
            name: concat!($prefix, stringify!($g)),
            comment: std::borrow::Cow::Borrowed($gc),
            kind: $crate::sys_vars::Kind::$gk($($ga),*),
            default: $crate::sys_vars::kinds::$gk::value($gd),
            props: $gp.plugin($owner).scope($crate::sys_vars::GLOBAL_SCOPE),
            alias_of: None,
            access: $crate::sys_vars::Access::Global {
                get: || $crate::sys_vars::Field::get(&$values.$g.get()),
                put: |x| {
                    let mut v = $values.$g.get();
                    $crate::sys_vars::Field::put(&mut v, x);
                    $values.$g.set(v);
                },
            },
        },)*];
    };
}

/// One line of the table for each definition; the sections say where the value is.
/// - `session`: a field of `SystemVariables`;
/// - `views`: another variable (or bit) in the field named after `@`;
/// - `extra`: a field that is no variable;
/// - `global`: a cell of `GLOBAL`;
/// - `special`: no value of its own;
/// - `aliases`: the old name of a variable.
macro_rules! sys_vars {
    (
        session { $($s:ident: $sk:ident($($sa:expr),*) = $sd:expr, $sp:expr, $sc:expr;)* }
        views { $($v:ident @ $vf:ident: $vk:ident($($va:expr),*) = $vd:expr, $vp:expr, $vc:expr;)* }
        extra { $($(#[$em:meta])* $e:ident: $et:ty = $ed:expr;)* }
        global { $($g:ident: $gk:ident($($ga:expr),*) = $gd:expr, $gp:expr, $gc:expr;)* }
        special { $($x:ident: $xk:ident($($xa:expr),*), $xp:expr, $xc:expr;)* }
        aliases { $($a:ident => $ab:ident;)* }
    ) => {
        /// `System_variables`: the session's copy of every system variable that has one, under its SQL name.
        #[derive(Clone, Debug)]
        pub struct SystemVariables {
            $(pub $s: <kinds::$sk as KindType>::Ty,)*
            $($(#[$em])* pub $e: $et,)*
        }

        impl SystemVariables {
            pub const DEFAULT: SystemVariables = SystemVariables {
                $($s: kinds::$sk::ty($sd),)*
                $($e: $ed,)*
            };
        }

        /// The variables that have a global value only.
        pub struct GlobalVariables {
            $(pub $g: <kinds::$gk as KindType>::Cell,)*
        }

        pub static GLOBAL: GlobalVariables = GlobalVariables { $($g: kinds::$gk::cell($gd),)* };

        pub(crate) static DEFINITIONS: &[SysVar] = &[
            $(SysVar {
                name: stringify!($s), comment: Cow::Borrowed($sc), kind: Kind::$sk($($sa),*),
                default: kinds::$sk::value($sd), props: $sp.scope(SESSION_SCOPE), alias_of: None,
                access: Access::Session { get: |v| Field::get(&v.$s), put: |v, x| Field::put(&mut v.$s, x) },
            },)*
            $(SysVar {
                name: stringify!($v), comment: Cow::Borrowed($vc), kind: Kind::$vk($($va),*),
                default: kinds::$vk::value($vd), props: $vp.scope(SESSION_SCOPE), alias_of: None,
                access: Access::Session { get: |v| Field::get(&v.$vf), put: |v, x| Field::put(&mut v.$vf, x) },
            },)*
            $(SysVar {
                name: stringify!($g), comment: Cow::Borrowed($gc), kind: Kind::$gk($($ga),*),
                default: kinds::$gk::value($gd), props: $gp.scope(GLOBAL_SCOPE), alias_of: None,
                access: Access::Global {
                    get: || Field::get(&GLOBAL.$g.get()),
                    put: |x| {
                        let mut v = GLOBAL.$g.get();
                        Field::put(&mut v, x);
                        GLOBAL.$g.set(v);
                    },
                },
            },)*
            $(SysVar {
                name: stringify!($x), comment: Cow::Borrowed($xc), kind: Kind::$xk($($xa),*),
                default: Value::Null, props: $xp.scope(ONLY_SESSION), alias_of: None, access: Access::Special,
            },)*
        ];

        pub(crate) static ALIASES: &[(&str, &str)] = &[$((stringify!($a), stringify!($ab)),)*];
    };
}
pub(crate) use sys_vars;
