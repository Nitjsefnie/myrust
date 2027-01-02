// Copyright (c) 2015, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/item_json_func.h, sql/item_json_func.cc.

//! The functions of JSON, and what other items ask of JSON values.

use crate::item_cmpfunc::ItemFuncLike;
use crate::item_geofunc_cast::geometry_to_json;
use crate::regexp_engine::{Limits, Regexp};
use crate::*;
use handler::{
    FieldKind, FieldType, ensure_utf8mb4, json_coerced, json_error, json_to_string, json_too_deep, json_written,
};
use json::json_schema::{Report, SchemaError, Validator};
use json::{JsonDom, JsonError, JsonObject, JsonPath, JsonRef, JsonType, JsonWrapper, ParseError, PathLeg, Shadow};
use session::Reported;
use session::sql_time::datetime_conversion_flags;
use std::cell::{Cell, RefCell};
use std::sync::Arc;
use strings::my_charset_utf8mb4_bin;

/// What a text that should be JSON is.
enum Validity {
    /// Its type or its character set is none that holds JSON, or it is a text that is none and need not be.
    Invalid,
    Null,
    Valid(JsonDom),
}

/// JSON values as others, with the warnings of `JsonCoercionWarnHandler`, which name the column or function `name`.
impl EvalContext<'_> {
    pub fn json_to_int(&mut self, value: JsonRef, name: &[u8]) -> Result<i64, Reported> {
        let value = json_coerced(self.thd, value.coerce_int().0, name);
        Ok(value.unwrap_or(0))
    }

    pub fn json_to_real(&mut self, value: JsonRef, name: &[u8]) -> Option<f64> {
        json_coerced(self.thd, value.coerce_real(), name)
    }

    pub fn json_to_decimal(&mut self, value: JsonRef, name: &[u8]) -> Option<MyDecimal> {
        json_coerced(self.thd, value.coerce_decimal(), name)
    }

    pub fn json_to_date(&mut self, value: JsonRef, flags: u32, name: &[u8]) -> Val<DateVal> {
        let flags = flags | datetime_conversion_flags(self.thd);
        Ok(json_coerced(self.thd, value.coerce_date(flags), name))
    }

    pub fn json_to_datetime(&mut self, value: JsonRef, flags: u32, name: &[u8]) -> Val<DatetimeVal> {
        let flags = flags | datetime_conversion_flags(self.thd);
        Ok(json_coerced(self.thd, value.coerce_datetime(flags), name))
    }

    pub fn json_to_time(&mut self, value: JsonRef, name: &[u8]) -> Val<TimeVal> {
        Ok(json_coerced(self.thd, value.coerce_time(), name))
    }

    /// The value as a tree of its own.
    pub fn into_dom(&mut self, value: JsonWrapper) -> Result<JsonDom, Reported> {
        value
            .into_dom()
            .ok_or_else(|| json_error(self.thd, JsonError::InvalidBinary))
    }

    /// `JsonParseDefaultErrorHandler`
    #[cold]
    pub fn json_parse_error(&mut self, e: &ParseError, arg_idx: usize, func_name: &str) -> Reported {
        json_too_deep(self.thd, e);
        let args = [
            (arg_idx as u32 + 1).into(),
            func_name.into(),
            e.message.into(),
            (e.offset as u32).into(),
            "".into(),
        ];
        self.thd.my_error(errors::ER_INVALID_JSON_TEXT_IN_PARAM, &args)
    }

    /// `get_normalized_field_type`
    fn normalized_field_type(&self, arg: ItemId) -> FieldType {
        self.items.normalized_field_type(arg)
    }

    /// `json_value`: the value of an item whose type is JSON; `None` for any other.
    pub fn json_value<'b>(&mut self, arg: ItemId, buf: &'b mut SqlString) -> Result<Option<Val2<'b>>, Reported> {
        match self.items[arg].base.data_type {
            FieldType::Null => {
                self.val_int(arg)?;
                Ok(Some(None))
            }
            FieldType::Json => Ok(Some(self.val_json(arg, buf)?)),
            _ => Ok(None),
        }
    }

    /// `json_is_valid`, for an argument of another type than JSON.
    fn json_is_valid(
        &mut self,
        arg: ItemId,
        arg_idx: usize,
        func_name: &str,
        require_str_or_json: bool,
    ) -> Result<Validity, Reported> {
        let field_type = self.normalized_field_type(arg);
        if !self.items.is_convertible_to_json(arg) {
            if require_str_or_json {
                let args = [(arg_idx as u32 + 1).into(), func_name.into()];
                return Err(self.thd.my_error(errors::ER_INVALID_TYPE_FOR_JSON, &args));
            }
            return Ok(Validity::Invalid);
        }
        if field_type == FieldType::Null {
            self.val_int(arg)?;
            return Ok(Validity::Null);
        }
        let mut text = Buf::new();
        if self.val_str(arg, &mut text)?.is_none() {
            return Ok(Validity::Null);
        }
        let mut converted = Vec::new();
        let utf8 = match ensure_utf8mb4(
            self.thd,
            text.as_bytes(),
            text.charset(),
            &mut converted,
            require_str_or_json,
        ) {
            Ok(Some(utf8)) => utf8,
            Ok(None) => return Ok(Validity::Invalid),
            Err(_) => {
                // Its type is as wrong as its character set.
                let args = [(arg_idx as u32 + 1).into(), func_name.into()];
                return Err(self.thd.my_error(errors::ER_INVALID_TYPE_FOR_JSON, &args));
            }
        };
        match json::parse(utf8) {
            Ok(dom) => Ok(Validity::Valid(dom)),
            Err(e) => Err(self.json_parse_error(&e, arg_idx, func_name)),
        }
    }

    /// `get_json_wrapper`: an argument that has to be JSON, or a text that is.
    pub fn get_json_wrapper<'b>(
        &mut self,
        args: &[ItemId],
        arg_idx: usize,
        func_name: &str,
        buf: &'b mut SqlString,
    ) -> Val<JsonWrapper<'b>> {
        let arg = args[arg_idx];
        if let Some(value) = self.json_value(arg, buf)? {
            return Ok(value);
        }
        match self.json_is_valid(arg, arg_idx, func_name, true)? {
            Validity::Valid(dom) => Ok(Some(dom.into())),
            Validity::Null => Ok(None),
            Validity::Invalid => unreachable!("that was an error"),
        }
    }

    /// `sql_scalar_to_json`: `scalar_string`: a string is a string; else it is parsed.
    pub fn sql_scalar_to_json(&mut self, arg: ItemId, func_name: &str, scalar_string: bool) -> Val<JsonDom> {
        use FieldType::*;
        let items = self.items;
        let me = &items[arg].base;
        let mut field_type = self.normalized_field_type(arg);
        if field_type == Json
            && let ItemKind::Param(p) = &items[arg].kind
        {
            field_type = p.data_type_actual();
        }
        Ok(match field_type {
            Int24 | Long | Short | Tiny | Longlong | Year => {
                let unsigned = match &items[arg].kind {
                    ItemKind::Param(p) => p.unsigned_actual.get(),
                    _ => me.unsigned_flag,
                };
                self.val_int(arg)?.map(|v| {
                    if unsigned {
                        JsonDom::Uint(v as u64)
                    } else {
                        JsonDom::Int(v)
                    }
                })
            }
            Datetime => self.val_date_temporal(arg)?.map(JsonDom::Datetime),
            Timestamp => self.val_date_temporal(arg)?.map(JsonDom::Timestamp),
            Date | Newdate => self.val_date(arg, 0)?.map(JsonDom::Date),
            Time => self.val_time(arg)?.map(JsonDom::Time),
            Newdecimal => self.val_decimal(arg)?.map(|v| JsonDom::Decimal(Box::new(v))),
            Double | Float => self.val_real(arg)?.map(JsonDom::Double),
            Geometry => {
                let mut value = Buf::new();
                if self.geometry_bytes(arg, &mut value)?.is_none() {
                    return Ok(None);
                }
                // With the long name of its reference system
                let json = geometry_to_json(self.thd, value.as_bytes(), func_name, i32::MAX.into(), 4)?;
                json.into_dom()
            }
            Blob | Bit | LongBlob | MediumBlob | TinyBlob => {
                let mut text = Buf::new();
                let some = self.val_str(arg, &mut text)?;
                some.map(|()| JsonDom::Opaque(field_type as u8, text.as_bytes().into()))
            }
            VarString | Varchar | Enum | Set | String => {
                let mut text = Buf::new();
                if self.val_str(arg, &mut text)?.is_none() {
                    return Ok(None);
                }
                let cs = text.charset();
                if std::ptr::eq(cs, my_charset_bin) || cs.mbminlen > 1 {
                    let tp = if cs.mbminlen > 1 { VarString } else { field_type };
                    return Ok(Some(JsonDom::Opaque(tp as u8, text.as_bytes().into())));
                }
                let mut converted = Vec::new();
                let utf8 = ensure_utf8mb4(self.thd, text.as_bytes(), cs, &mut converted, true)?.unwrap_or_default();
                if scalar_string {
                    return Ok(Some(JsonDom::String(utf8.into())));
                }
                let parsed = json::parse(utf8);
                Some(parsed.map_err(|e| self.json_parse_error(&e, 0, func_name))?)
            }
            Null | Invalid => None,
            _ => return Err(self.thd.my_error(errors::ER_INVALID_CAST_TO_JSON, &[])),
        })
    }

    /// `get_json_atom_wrapper`: any value as JSON; a text is a string.
    pub fn json_atom<'b>(&mut self, arg: ItemId, func_name: &str, buf: &'b mut SqlString) -> Val<JsonWrapper<'b>> {
        if let Some(value) = self.json_value(arg, buf)? {
            return Ok(value);
        }
        if self.items.is_bool_func(arg) {
            // NULL is no truth value, but no NULL either.
            let value = self.val_int(arg)?;
            return Ok(value.map(|v| JsonDom::Boolean(v != 0).into()));
        }
        Ok(self.sql_scalar_to_json(arg, func_name, true)?.map(JsonWrapper::Owned))
    }

    /// `get_atom_null_as_null`: as `json_atom`, and NULL is the null of JSON.
    pub fn json_atom_or_null(&mut self, arg: ItemId, func_name: &str) -> Result<JsonDom, Reported> {
        let mut buf = Buf::new();
        match self.json_atom(arg, func_name, &mut buf)? {
            Some(value) => self.into_dom(value),
            None => Ok(JsonDom::Null),
        }
    }

    /// `Json_wrapper::make_sort_key` of an item of type JSON: how much of `to` the key takes, and the warning about what has no order.
    pub fn json_sort_key(&mut self, id: ItemId, to: &mut [u8], hash: &mut u64) -> Val<usize> {
        let mut buf = Buf::new();
        let Some(value) = self.val_json(id, &mut buf)? else {
            return Ok(None);
        };
        let (length, is_container) = value.get().make_sort_key(to);
        if is_container {
            let args = ["sorting of non-scalar JSON values".into()];
            self.warn_checked(errors::ER_NOT_SUPPORTED_YET, &args)?;
        }
        *hash = value.get().make_hash_key(*hash);
        Ok(Some(length))
    }

    /// `parse_path`
    pub fn parse_path(&mut self, text: &SqlString, forbid_wildcards: bool) -> Result<JsonPath, Reported> {
        parse_path(self.thd, text, forbid_wildcards)
    }

    /// `get_json_object_member_name`
    pub fn json_member_name(&mut self, arg: ItemId) -> Result<Box<[u8]>, Reported> {
        let mut text = Buf::new();
        if self.val_str(arg, &mut text)?.is_none() {
            return Err(self.thd.my_error(errors::ER_JSON_DOCUMENT_NULL_KEY, &[]));
        }
        let mut converted = Vec::new();
        let utf8 = ensure_utf8mb4(self.thd, text.as_bytes(), text.charset(), &mut converted, true)?;
        Ok(utf8.unwrap_or_default().into())
    }
}

/// A document as its text.
pub fn json_text(dom: &JsonDom) -> Vec<u8> {
    let mut text = Vec::new();
    // What is nested too deeply ends there.
    let _ = JsonRef::Dom(dom).to_string(&mut text, true, usize::MAX);
    text
}

/// The value of an item of type JSON, or NULL.
type Val2<'b> = Option<JsonWrapper<'b>>;

fn parse_path(thd: &mut session::Thd, text: &SqlString, forbid_wildcards: bool) -> Result<JsonPath, Reported> {
    let mut converted = Vec::new();
    let utf8 = ensure_utf8mb4(thd, text.as_bytes(), text.charset(), &mut converted, true)?.unwrap_or_default();
    match json::parse_path(utf8) {
        Ok(path) if forbid_wildcards && path.can_match_many() => {
            Err(thd.my_error(errors::ER_INVALID_JSON_PATH_WILDCARD, &[]))
        }
        Ok(path) => Ok(path),
        Err(at) => Err(thd.my_error(errors::ER_INVALID_JSON_PATH, &[(at as u32).into(), "".into()])),
    }
}

impl Items {
    /// `supports_partial_update`: the item makes the new value of a JSON column out of the old one by `JSON_SET`, `JSON_REPLACE` and `JSON_REMOVE`.
    pub fn supports_partial_update(&self, value: ItemId, table: TableId, field_index: u16) -> bool {
        let ItemKind::Func(f) = &self[value].kind else {
            return false;
        };
        let Some(function) = f.imp.as_any().downcast_ref::<ItemJsonFunc>() else {
            return false;
        };
        let document = self.real_item(f.args[0]);
        matches!(function.kind, JsonKind::Set | JsonKind::Replace | JsonKind::Remove)
            && match &self[document].kind {
                ItemKind::Field(f) => f.table == Some(table) && f.field_index == field_index,
                _ => self.supports_partial_update(document, table, field_index),
            }
    }

    /// `mark_for_partial_update`
    pub fn mark_for_partial_update(&self, value: ItemId) {
        if let ItemKind::Func(f) = &self[value].kind
            && let Some(function) = f.imp.as_any().downcast_ref::<ItemJsonFunc>()
        {
            function.partial_update.set(true);
            self.mark_for_partial_update(self.real_item(f.args[0]));
        }
    }

    fn normalized_field_type(&self, arg: ItemId) -> FieldType {
        use FieldType::*;
        let base = &self[arg].base;
        match base.data_type {
            TinyBlob | Blob | MediumBlob | LongBlob => {
                if !std::ptr::eq(base.collation.collation, my_charset_bin) {
                    return Varchar;
                }
                match (&self[arg].kind, self.field_of(arg)) {
                    (ItemKind::Field(_), Some(field)) => match field.kind {
                        FieldKind::Blob { packlength: 1 } => TinyBlob,
                        FieldKind::Blob { packlength: 2 } => Blob,
                        FieldKind::Blob { packlength: 3 } => MediumBlob,
                        _ => LongBlob,
                    },
                    _ => base.data_type,
                }
            }
            t => t,
        }
    }

    /// `is_convertible_to_json`
    fn is_convertible_to_json(&self, arg: ItemId) -> bool {
        use FieldType::*;
        match self.normalized_field_type(arg) {
            Null | Json => true,
            String | VarString | Varchar | Blob | LongBlob | MediumBlob | TinyBlob => {
                let is_enum = |f: &handler::Field| matches!(f.kind, FieldKind::Enum { .. } | FieldKind::Set { .. });
                !matches!(self[arg].kind, ItemKind::Field(_)) || !self.field_of(arg).is_some_and(is_enum)
            }
            _ => false,
        }
    }
}

impl ResolveContext<'_> {
    /// `mark_json_as_scalar`
    pub fn mark_json_as_scalar(&mut self, arg: ItemId) {
        let real = self.items.real_item(arg);
        if let ItemKind::Param(p) = &mut self.items[real].kind {
            p.json_as_scalar = true;
        }
    }

    /// `check_convertible_to_json`
    pub(crate) fn check_convertible_to_json(
        &mut self,
        arg: ItemId,
        number: u32,
        func_name: &str,
    ) -> Result<(), Reported> {
        if self.items.is_convertible_to_json(arg) {
            return Ok(());
        }
        let args = [number.into(), func_name.into()];
        Err(self.thd.my_error(errors::ER_INVALID_TYPE_FOR_JSON, &args))
    }

    /// Parameters at these places take the type.
    fn json_param_types(&mut self, args: &[ItemId], json: std::ops::Range<usize>) -> Result<(), Reported> {
        for (i, &arg) in args.iter().enumerate() {
            let is_json = json.contains(&i);
            self.param_type_is_default(&[arg], if is_json { FieldType::Json } else { FieldType::Varchar })?;
        }
        Ok(())
    }
}

/// `Json_path_cache`: the paths of a function, those that are constant parsed once.
#[derive(Default)]
struct PathCache(RefCell<Vec<Option<Option<Arc<JsonPath>>>>>);

impl Clone for PathCache {
    fn clone(&self) -> PathCache {
        PathCache::default()
    }
}

impl PathCache {
    /// `parse_and_cache_path`, `get_path`
    fn get(&self, cx: &mut EvalContext, args: &[ItemId], arg_idx: usize, forbid_wildcards: bool) -> Val<Arc<JsonPath>> {
        if let Some(Some(path)) = self.0.borrow().get(arg_idx) {
            return Ok(path.clone());
        }
        let mut text = Buf::new();
        let path = match cx.val_str(args[arg_idx], &mut text)? {
            Some(()) => Some(Arc::new(cx.parse_path(&text, forbid_wildcards)?)),
            None => None,
        };
        if cx.items[args[arg_idx]].base.const_for_execution() {
            let mut paths = self.0.borrow_mut();
            if paths.len() <= arg_idx {
                paths.resize(arg_idx + 1, None);
            }
            paths[arg_idx] = Some(path.clone());
        }
        Ok(path)
    }

    fn clear(&self) {
        self.0.borrow_mut().clear();
    }
}

/// `parse_and_cache_ooa`: whether the argument says `one`.
#[derive(Clone, Default)]
struct OneOrAll(Cell<Option<Option<bool>>>);

impl OneOrAll {
    fn is_one(&self, cx: &mut EvalContext, arg: ItemId, func_name: &str) -> Val<bool> {
        let is_const = cx.items[arg].base.const_for_execution();
        if let (true, Some(known)) = (is_const, self.0.get()) {
            return Ok(known);
        }
        let mut text = Buf::new();
        let one = match cx.val_str(arg, &mut text)? {
            None => None,
            Some(()) => {
                let mut utf8 = Buf::new();
                utf8.copy_converted(text.as_bytes(), text.charset(), my_charset_utf8mb4_bin);
                // `my_strcasecmp` ends at a NUL byte.
                let word = utf8.as_bytes().split(|&c| c == 0).next().unwrap_or_default();
                match () {
                    () if word.eq_ignore_ascii_case(b"all") => Some(false),
                    () if word.eq_ignore_ascii_case(b"one") => Some(true),
                    () => {
                        let args = [func_name.into()];
                        return Err(cx.thd.my_error(errors::ER_JSON_BAD_ONE_OR_ALL_ARG, &args));
                    }
                }
            }
        };
        self.0.set(Some(one));
        Ok(one)
    }
}

/// The functions with an integer for a value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JsonIntKind {
    Valid,
    Contains,
    ContainsPath,
    Length,
    Depth,
    StorageSize,
    StorageFree,
    Overlaps,
    MemberOf,
}

/// `Item_func_json_valid`, `Item_func_json_contains` and the others that are an `Item_int_func` or `Item_bool_func`.
#[derive(Clone)]
pub struct ItemFuncJsonInt {
    kind: JsonIntKind,
    paths: PathCache,
    one_or_all: OneOrAll,
}

impl ItemFuncJsonInt {
    pub fn new(kind: JsonIntKind) -> ItemFuncJsonInt {
        ItemFuncJsonInt {
            kind,
            paths: PathCache::default(),
            one_or_all: OneOrAll::default(),
        }
    }

    fn contains_path(&self, cx: &mut EvalContext, args: &[ItemId]) -> Val<i64> {
        let name = self.func_name();
        let mut buf = Buf::new();
        let Some(mut doc) = cx.get_json_wrapper(args, 0, name, &mut buf)? else {
            return Ok(None);
        };
        let Some(one) = self.one_or_all.is_one(cx, args[1], name)? else {
            return Ok(None);
        };
        let mut result = 0;
        for i in 2..args.len() {
            let Some(path) = self.paths.get(cx, args, i, false)? else {
                return Ok(None);
            };
            let found = !seek(cx, &mut doc, &path, true, true)?.is_empty();
            result = found as i64;
            if found == one {
                break;
            }
        }
        Ok(Some(result))
    }
}

/// `Json_wrapper::seek`; broken JSON is an error.
pub(crate) fn seek<'s>(
    cx: &mut EvalContext,
    doc: &'s mut JsonWrapper,
    path: &JsonPath,
    auto_wrap: bool,
    only_need_one: bool,
) -> Result<Vec<JsonRef<'s>>, Reported> {
    let hits = doc.seek(&path.legs, auto_wrap, only_need_one);
    hits.ok_or_else(|| json_error(cx.thd, JsonError::InvalidBinary))
}

/// `Item_func_json_overlaps::val_int`
fn overlaps(a: JsonRef, b: JsonRef) -> bool {
    let (mut a, mut b) = (a, b);
    if b.is_array() && (!a.is_array() || b.length() > a.length()) {
        std::mem::swap(&mut a, &mut b);
    }
    match a.json_type() {
        JsonType::Array => {
            let mut sorted: Vec<JsonRef> = (0..a.length()).map(|i| a.at(i)).collect();
            sorted.sort_unstable_by(|x, y| x.compare(*y, None));
            let elements = if b.is_array() { b.length() } else { 1 };
            (0..elements).any(|i| sorted.binary_search_by(|x| x.compare(b.at(i), None)).is_ok())
        }
        JsonType::Object => {
            b.json_type() == JsonType::Object
                && a.members()
                    .any(|(key, value)| b.lookup(key).is_some_and(|other| other.compare(value, None).is_eq()))
        }
        _ => a.compare(b, None).is_eq(),
    }
}

impl FuncImpl for ItemFuncJsonInt {
    fn func_name(&self) -> &'static str {
        match self.kind {
            JsonIntKind::Valid => "json_valid",
            JsonIntKind::Contains => "json_contains",
            JsonIntKind::ContainsPath => "json_contains_path",
            JsonIntKind::Length => "json_length",
            JsonIntKind::Depth => "json_depth",
            JsonIntKind::StorageSize => "json_storage_size",
            JsonIntKind::StorageFree => "json_storage_free",
            JsonIntKind::Overlaps => "json_overlaps",
            JsonIntKind::MemberOf => "member of",
        }
    }
    fn functype(&self) -> Functype {
        match self.kind {
            JsonIntKind::Valid => Functype::JsonValid,
            JsonIntKind::Contains => Functype::JsonContains,
            JsonIntKind::ContainsPath => Functype::JsonContainsPath,
            JsonIntKind::Length => Functype::JsonLength,
            JsonIntKind::Depth => Functype::JsonDepth,
            JsonIntKind::StorageSize => Functype::JsonStorageSize,
            JsonIntKind::StorageFree => Functype::JsonStorageFree,
            JsonIntKind::Overlaps => Functype::JsonOverlaps,
            JsonIntKind::MemberOf => Functype::MemberOf,
        }
    }
    fn base(&self) -> Base {
        Base::Int
    }
    fn init(&mut self, me: &mut ItemBase) {
        if matches!(self.kind, JsonIntKind::Overlaps | JsonIntKind::MemberOf) {
            me.set_data_type_bool();
        }
    }
    /// Those that `is_bool_func` holds for, though most of them are an `Item_int_func`.
    fn is_bool_func(&self) -> bool {
        matches!(
            self.kind,
            JsonIntKind::Valid
                | JsonIntKind::Contains
                | JsonIntKind::ContainsPath
                | JsonIntKind::Overlaps
                | JsonIntKind::MemberOf
        )
    }
    fn resolve_type(
        &mut self,
        cx: &mut ResolveContext,
        me: &mut ItemBase,
        args: &mut [ItemId],
    ) -> Result<(), Reported> {
        if self.kind == JsonIntKind::Overlaps {
            return cx.param_type_uses_non_param(args, FieldType::Varchar);
        }
        cx.reject_args(self.func_name(), args, FieldType::Vector)?;
        let json = match self.kind {
            JsonIntKind::StorageSize | JsonIntKind::StorageFree | JsonIntKind::MemberOf => 0..args.len(),
            _ => 0..1,
        };
        cx.json_param_types(args, json)?;
        if self.kind == JsonIntKind::MemberOf {
            cx.mark_json_as_scalar(args[0]);
        }
        if !matches!(self.kind, JsonIntKind::StorageFree | JsonIntKind::MemberOf) {
            me.nullable = true;
        }
        Ok(())
    }
    fn int_op(&self, cx: &mut EvalContext, _me: &ItemBase, args: &[ItemId]) -> Val<i64> {
        let name = self.func_name();
        let mut buf = Buf::new();
        match self.kind {
            JsonIntKind::Valid => {
                if let Some(value) = cx.json_value(args[0], &mut buf)? {
                    return Ok(value.map(|_| 1));
                }
                // A text that is no JSON is no error here, but one that is nested too deeply is.
                let mut text = Buf::new();
                if !cx.items.is_convertible_to_json(args[0]) {
                    return Ok(Some(0));
                }
                if cx.val_str(args[0], &mut text)?.is_none() {
                    return Ok(None);
                }
                let mut converted = Vec::new();
                let utf8 = ensure_utf8mb4(cx.thd, text.as_bytes(), text.charset(), &mut converted, false)?;
                let valid = match utf8.map(json::is_valid_json_syntax) {
                    None => false,
                    Some(Ok(())) => true,
                    Some(Err(e)) => {
                        json_too_deep(cx.thd, &e);
                        cx.thd.check_error()?;
                        false
                    }
                };
                Ok(Some(valid as i64))
            }
            JsonIntKind::Contains => {
                let mut other = Buf::new();
                let Some(mut doc) = cx.get_json_wrapper(args, 0, name, &mut buf)? else {
                    return Ok(None);
                };
                let Some(containee) = cx.get_json_wrapper(args, 1, name, &mut other)? else {
                    return Ok(None);
                };
                if args.len() < 3 {
                    return Ok(Some(json::json_wrapper_contains(doc.get(), containee.get()) as i64));
                }
                let Some(path) = self.paths.get(cx, args, 2, true)? else {
                    return Ok(None);
                };
                let hits = seek(cx, &mut doc, &path, true, false)?;
                Ok(hits
                    .first()
                    .map(|hit| json::json_wrapper_contains(*hit, containee.get()) as i64))
            }
            JsonIntKind::ContainsPath => self.contains_path(cx, args),
            JsonIntKind::Length => Ok(cx
                .get_json_wrapper(args, 0, name, &mut buf)?
                .map(|doc| doc.get().length() as i64)),
            JsonIntKind::Depth => Ok(cx
                .get_json_wrapper(args, 0, name, &mut buf)?
                .map(|doc| doc.get().depth() as i64)),
            JsonIntKind::StorageSize => {
                let Some(doc) = cx.get_json_wrapper(args, 0, name, &mut buf)? else {
                    return Ok(None);
                };
                let mut binary = Buf::new();
                let written = doc.get().to_binary(binary.clear());
                written.map_err(|e| json_error(cx.thd, e))?;
                if binary.len() > cx.thd.variables.max_allowed_packet as usize {
                    return Err(json_error(cx.thd, JsonError::PacketOverflow));
                }
                Ok(Some(binary.len() as i64))
            }
            JsonIntKind::StorageFree => {
                let Some(doc) = cx.get_json_wrapper(args, 0, name, &mut buf)? else {
                    return Ok(None);
                };
                let space = doc.get().free_space();
                Ok(Some(space.map_err(|e| json_error(cx.thd, e))? as i64))
            }
            JsonIntKind::Overlaps => {
                let mut other = Buf::new();
                let Some(a) = cx.get_json_wrapper(args, 0, name, &mut buf)? else {
                    return Ok(None);
                };
                let Some(b) = cx.get_json_wrapper(args, 1, name, &mut other)? else {
                    return Ok(None);
                };
                Ok(Some(overlaps(a.get(), b.get()) as i64))
            }
            JsonIntKind::MemberOf => {
                let mut other = Buf::new();
                let Some(a) = cx.json_atom(args[0], name, &mut buf)? else {
                    return Ok(None);
                };
                let Some(b) = cx.get_json_wrapper(args, 1, name, &mut other)? else {
                    return Ok(None);
                };
                let (a, b) = (a.get(), b.get());
                let elements = if b.is_array() { b.length() } else { 1 };
                let found = (0..elements).any(|i| a.compare(b.at(i), None).is_eq());
                Ok(Some(found as i64))
            }
        }
    }
    fn print(&self, p: &mut Printer, _me: &ItemBase, args: &[ItemId]) {
        if self.kind == JsonIntKind::MemberOf {
            p.item(args[0]);
            p.text(" member of (");
            p.item(args[1]);
        } else {
            p.text(self.func_name());
            p.text("(");
            p.args(args);
        }
        p.text(")");
    }
    fn cleanup(&self) {
        self.paths.clear();
        self.one_or_all.0.set(None);
    }
    func_boilerplate!();
}

/// The functions with a text for a value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JsonStrKind {
    Type,
    Quote,
    Unquote,
    Pretty,
}

/// `Item_func_json_type`, `Item_func_json_quote`, `Item_func_json_unquote`, `Item_func_json_pretty`
#[derive(Clone)]
pub struct ItemFuncJsonStr(pub JsonStrKind);

impl ItemFuncJsonStr {
    /// The text of an argument that is no JSON, and that it is of a type for text.
    fn text(&self, cx: &mut EvalContext, arg: ItemId, out: &mut SqlString) -> Val<()> {
        use FieldType::*;
        if cx.val_str(arg, out)?.is_none() {
            return Ok(None);
        }
        let is_text = matches!(
            cx.items[arg].base.data_type,
            String | VarString | Varchar | Blob | LongBlob | MediumBlob | TinyBlob
        );
        if !is_text {
            let args = ["1".into(), self.func_name().into()];
            return Err(cx.thd.my_error(errors::ER_INCORRECT_TYPE, &args));
        }
        Ok(Some(()))
    }
}

impl FuncImpl for ItemFuncJsonStr {
    fn func_name(&self) -> &'static str {
        match self.0 {
            JsonStrKind::Type => "json_type",
            JsonStrKind::Quote => "json_quote",
            JsonStrKind::Unquote => "json_unquote",
            JsonStrKind::Pretty => "json_pretty",
        }
    }
    fn functype(&self) -> Functype {
        match self.0 {
            JsonStrKind::Type => Functype::JsonType,
            JsonStrKind::Quote => Functype::JsonQuote,
            JsonStrKind::Unquote => Functype::JsonUnquote,
            JsonStrKind::Pretty => Functype::JsonPretty,
        }
    }
    fn base(&self) -> Base {
        Base::Str
    }
    fn resolve_type(
        &mut self,
        cx: &mut ResolveContext,
        me: &mut ItemBase,
        args: &mut [ItemId],
    ) -> Result<(), Reported> {
        cx.reject_args(self.func_name(), args, FieldType::Vector)?;
        let is_json = matches!(self.0, JsonStrKind::Type | JsonStrKind::Pretty);
        cx.json_param_types(args, 0..is_json as usize)?;
        let length = match self.0 {
            // `kMaxJsonTypeNameLength + 1`
            JsonStrKind::Type => 17,
            // Each character may become `\uXXXX`, and there are quotes.
            JsonStrKind::Quote => (u64::from(cx.base(args[0]).max_char_length()) * 6 + 2).min(u32::MAX.into()) as u32,
            JsonStrKind::Unquote => cx.base(args[0]).max_char_length(),
            // `MAX_BLOB_WIDTH`
            JsonStrKind::Pretty => 1 << 24,
        };
        me.collation = DTCollation::new(my_charset_utf8mb4_bin, me.collation.derivation);
        me.set_data_type_string_32(length);
        if self.0 != JsonStrKind::Pretty {
            me.nullable = true;
        }
        Ok(())
    }
    fn str_op(&self, cx: &mut EvalContext, _me: &ItemBase, args: &[ItemId], out: &mut SqlString) -> Val<()> {
        let name = self.func_name();
        let mut buf = Buf::new();
        match self.0 {
            JsonStrKind::Type => {
                let doc = cx.get_json_wrapper(args, 0, name, &mut buf)?;
                Ok(doc.map(|doc| out.copy_from(doc.get().type_name().as_bytes(), my_charset_utf8mb4_bin)))
            }
            JsonStrKind::Pretty => {
                let Some(doc) = cx.get_json_wrapper(args, 0, name, &mut buf)? else {
                    return Ok(None);
                };
                let max = cx.thd.variables.max_allowed_packet as usize;
                let written = doc.get().to_pretty_string(out.clear(), max);
                json_written(cx.thd, written, name.as_bytes(), out)
            }
            JsonStrKind::Quote => {
                if self.text(cx, args[0], &mut buf)?.is_none() {
                    return Ok(None);
                }
                let mut converted = Vec::new();
                let utf8 = ensure_utf8mb4(cx.thd, buf.as_bytes(), buf.charset(), &mut converted, true)?;
                json::double_quote(utf8.unwrap_or_default(), out.clear());
                out.set_charset(my_charset_utf8mb4_bin);
                Ok(Some(()))
            }
            JsonStrKind::Unquote => {
                if cx.items[args[0]].base.data_type == FieldType::Json {
                    let Some(doc) = cx.get_json_wrapper(args, 0, name, &mut buf)? else {
                        return Ok(None);
                    };
                    return json_to_string(cx.thd, doc.get(), false, name.as_bytes(), out);
                }
                if self.text(cx, args[0], &mut buf)?.is_none() {
                    return Ok(None);
                }
                let mut converted = Vec::new();
                let utf8 = ensure_utf8mb4(cx.thd, buf.as_bytes(), buf.charset(), &mut converted, true)?;
                let utf8 = utf8.unwrap_or_default();
                if utf8.len() < 2 || !utf8.starts_with(b"\"") || !utf8.ends_with(b"\"") {
                    out.copy_from(utf8, my_charset_utf8mb4_bin);
                    return Ok(Some(()));
                }
                match json::parse(utf8) {
                    Ok(JsonDom::String(text)) => {
                        out.copy_from(&text, my_charset_utf8mb4_bin);
                        Ok(Some(()))
                    }
                    Ok(_) => unreachable!("what stands in quotes is a string"),
                    Err(e) => Err(cx.json_parse_error(&e, 0, name)),
                }
            }
        }
    }
    func_boilerplate!();
}

/// The functions whose value is JSON.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JsonKind {
    Cast,
    Keys,
    Extract,
    ArrayAppend,
    Insert,
    ArrayInsert,
    Set,
    Replace,
    Array,
    Object,
    Search,
    Remove,
    MergePreserve,
    MergePatch,
}

/// `Item_json_func` and its subclasses.
#[derive(Clone)]
pub struct ItemJsonFunc {
    kind: JsonKind,
    paths: PathCache,
    one_or_all: OneOrAll,
    /// Of `JSON_SEARCH`: `m_source_string_item` and `m_like_node`.
    like: Option<(ItemId, ItemId)>,
    /// `m_partial_update_column`: the value goes back into the column that the document comes from, and is changed where it lies.
    partial_update: Cell<bool>,
}

impl ItemJsonFunc {
    pub fn new(kind: JsonKind) -> ItemJsonFunc {
        ItemJsonFunc {
            kind,
            paths: PathCache::default(),
            one_or_all: OneOrAll::default(),
            like: None,
            partial_update: Cell::new(false),
        }
    }

    /// The changes that can be made where the document lies. Comes back with the first argument that is left, and what the document is then.
    fn update_in_place(&self, cx: &mut EvalContext, args: &[ItemId], shadow: &mut Shadow) -> Val<usize> {
        let step = if self.kind == JsonKind::Remove { 1 } else { 2 };
        let mut paths = Vec::with_capacity(args.len());
        if self.kind == JsonKind::Remove {
            // All paths are looked at before the first change.
            let Some(checked) = self.removed_paths(cx, args)? else {
                return Ok(None);
            };
            paths = checked;
        }
        for i in (1..args.len()).step_by(step) {
            let path = match paths.get(i - 1) {
                Some(path) => Some(path.clone()),
                None => self.paths.get(cx, args, i, true)?,
            };
            let Some(path) = path else {
                return Ok(None);
            };
            let mut doc = JsonWrapper::from(json::parse_binary(&shadow.document));
            let path = json::clone_without_autowrapping(&path, &mut doc);
            let path = path.ok_or_else(|| json_error(cx.thd, JsonError::InvalidBinary))?;
            if self.kind == JsonKind::Remove {
                shadow.remove(&path);
                continue;
            }
            let value = cx.json_atom_or_null(args[i + 1], self.func_name())?;
            let done = shadow.update(&path, JsonRef::Dom(&value), self.kind == JsonKind::Replace);
            if done.map_err(|e| json_error(cx.thd, e))?.is_none() {
                return Ok(Some(i));
            }
        }
        Ok(Some(args.len()))
    }

    /// The paths of `JSON_REMOVE`, none of which may be the whole document.
    fn removed_paths(&self, cx: &mut EvalContext, args: &[ItemId]) -> Val<Vec<Arc<JsonPath>>> {
        let mut paths = Vec::with_capacity(args.len());
        for i in 1..args.len() {
            let Some(path) = self.paths.get(cx, args, i, true)? else {
                return Ok(None);
            };
            paths.push(path);
        }
        if paths.iter().any(|p| p.legs.is_empty()) {
            return Err(cx.thd.my_error(errors::ER_JSON_VACUOUS_PATH, &[]));
        }
        Ok(Some(paths))
    }

    /// `Item_func_modify_json_in_path`
    fn modifies(&self) -> bool {
        matches!(
            self.kind,
            JsonKind::ArrayAppend | JsonKind::Insert | JsonKind::ArrayInsert | JsonKind::Set | JsonKind::Replace
        )
    }

    fn extract<'b>(&self, cx: &mut EvalContext, args: &[ItemId], mut doc: JsonWrapper<'b>) -> Val<JsonWrapper<'b>> {
        if args.len() == 2 {
            let Some(path) = self.paths.get(cx, args, 1, false)? else {
                return Ok(None);
            };
            if !path.can_match_many() {
                // A part of a document that lies elsewhere is not copied.
                if let JsonWrapper::Ref(JsonRef::Binary(value)) = doc {
                    return Ok(value.seek_one(&path.legs).map(JsonWrapper::from));
                }
                let hit = seek(cx, &mut doc, &path, true, false)?.first().copied();
                return Ok(hit.and_then(JsonRef::to_dom).map(JsonWrapper::Owned));
            }
        }
        let mut found = Vec::new();
        for i in 1..args.len() {
            let Some(path) = self.paths.get(cx, args, i, false)? else {
                return Ok(None);
            };
            let hits = seek(cx, &mut doc, &path, true, false)?;
            found.extend(hits.into_iter().filter_map(JsonRef::to_dom));
        }
        Ok((!found.is_empty()).then(|| JsonDom::Array(found).into()))
    }

    /// `Item_func_json_array_append::val_json` and the others that change a document one path after the other.
    /// `from` is the first argument that has not been done.
    fn modify(&self, cx: &mut EvalContext, args: &[ItemId], mut doc: JsonDom, from: usize) -> Val<JsonDom> {
        let name = self.func_name();
        for i in (from..args.len()).step_by(2) {
            let Some(path) = self.paths.get(cx, args, i, true)? else {
                return Ok(None);
            };
            match self.kind {
                JsonKind::ArrayAppend => {
                    if let Some(hit) = doc.seek_one_mut(&path.legs, true) {
                        let value = cx.json_atom_or_null(args[i + 1], name)?;
                        array_of(hit).push(value);
                    }
                }
                JsonKind::Insert => {
                    let Some((leg, parents)) = path.legs.split_last() else {
                        continue;
                    };
                    if doc.seek_one_mut(&path.legs, true).is_some() {
                        continue;
                    }
                    if let Some(hit) = doc.seek_one_mut(parents, true) {
                        let value = cx.json_atom_or_null(args[i + 1], name)?;
                        insert_at(hit, leg, value);
                    }
                }
                JsonKind::ArrayInsert => {
                    let Some((PathLeg::ArrayCell(index), parents)) = path.legs.split_last() else {
                        return Err(cx.thd.my_error(errors::ER_INVALID_JSON_PATH_ARRAY_CELL, &[]));
                    };
                    if let Some(JsonDom::Array(array)) = doc.seek_one_mut(parents, false) {
                        let value = cx.json_atom_or_null(args[i + 1], name)?;
                        array.insert(index.position(array.len()).position, value);
                    }
                }
                _ => {
                    let mut wrapper = JsonWrapper::Owned(doc);
                    let path = json::clone_without_autowrapping(&path, &mut wrapper);
                    let path = path.expect("a tree is JSON");
                    doc = wrapper.into_dom().expect("a tree is JSON");
                    let value = cx.json_atom_or_null(args[i + 1], name)?;
                    if let Some(hit) = doc.seek_exact_mut(&path.legs) {
                        *hit = value;
                    } else if self.kind == JsonKind::Set
                        && let Some((leg, parents)) = path.legs.split_last()
                        && let Some(hit) = doc.seek_exact_mut(parents)
                    {
                        insert_at(hit, leg, value);
                    }
                }
            }
        }
        Ok(Some(doc))
    }

    fn remove(&self, cx: &mut EvalContext, args: &[ItemId], mut doc: JsonDom) -> Val<JsonDom> {
        let Some(paths) = self.removed_paths(cx, args)? else {
            return Ok(None);
        };
        for path in paths {
            let mut wrapper = JsonWrapper::Owned(doc);
            let path = json::clone_without_autowrapping(&path, &mut wrapper).expect("a tree is JSON");
            doc = wrapper.into_dom().expect("a tree is JSON");
            let Some((leg, parents)) = path.legs.split_last() else {
                continue;
            };
            match (doc.seek_exact_mut(parents), leg) {
                (Some(JsonDom::Object(object)), PathLeg::Member(name)) => {
                    object.remove(name);
                }
                (Some(JsonDom::Array(array)), PathLeg::ArrayCell(index)) => {
                    let index = index.position(array.len());
                    if index.within_bounds {
                        array.remove(index.position);
                    }
                }
                _ => {}
            }
        }
        Ok(Some(doc))
    }

    fn merge_patch(&self, cx: &mut EvalContext, args: &[ItemId]) -> Val<JsonDom> {
        let mut buf = Buf::new();
        let mut result = match cx.get_json_wrapper(args, 0, self.func_name(), &mut buf)? {
            Some(doc) => Some(cx.into_dom(doc)?),
            None => None,
        };
        for i in 1..args.len() {
            let mut buf = Buf::new();
            let patch = match cx.get_json_wrapper(args, i, self.func_name(), &mut buf)? {
                Some(patch) => cx.into_dom(patch)?,
                None => {
                    result = None;
                    continue;
                }
            };
            // What is no object replaces everything before it, an unknown value included.
            let JsonDom::Object(patch) = patch else {
                result = Some(patch);
                continue;
            };
            result = result.map(|target| {
                let mut target = match target {
                    JsonDom::Object(object) => object,
                    _ => JsonObject::default(),
                };
                target.merge_patch(patch);
                JsonDom::Object(target)
            });
        }
        Ok(result)
    }

    /// `Item_func_json_search::val_json`
    fn search(&self, cx: &mut EvalContext, args: &[ItemId]) -> Val<JsonDom> {
        let name = self.func_name();
        let mut buf = Buf::new();
        let Some(mut doc) = cx.get_json_wrapper(args, 0, name, &mut buf)? else {
            return Ok(None);
        };
        let Some(one) = self.one_or_all.is_one(cx, args[1], name)? else {
            return Ok(None);
        };
        let mut matches = Matches {
            like: self.like.expect("it is resolved"),
            one,
            paths: Vec::new(),
            seen: Default::default(),
        };
        if args.len() < 5 {
            matches.find(cx, doc.get(), &mut b"$".to_vec())?;
        } else {
            let mut paths = Vec::with_capacity(args.len() - 4);
            for i in 4..args.len() {
                let Some(path) = self.paths.get(cx, args, i, false)? else {
                    return Ok(None);
                };
                paths.push(path);
            }
            for path in paths {
                if matches.is_done() {
                    break;
                }
                let mut text = Vec::new();
                if !path.can_match_many() {
                    path.write(&mut text);
                    if let Some(&hit) = seek(cx, &mut doc, &path, false, false)?.first() {
                        matches.find(cx, hit, &mut text)?;
                    }
                    continue;
                }
                let dom = cx.into_dom(doc)?;
                let hits = dom.seek(&path.legs, false, false);
                let places: std::collections::HashSet<*const JsonDom> = hits.iter().map(|&h| h as *const _).collect();
                let mut found = Vec::new();
                dom.walk(&mut JsonPath::default(), &mut |value, path| {
                    if places.contains(&(value as *const _)) {
                        found.push((value as *const JsonDom, value, path.clone()));
                    }
                    true
                });
                // In the order in which the path leads to them.
                for hit in hits {
                    if matches.is_done() {
                        break;
                    }
                    let place = found.iter().find(|f| std::ptr::eq(f.0, hit)).expect("it is there");
                    text.clear();
                    place.2.write(&mut text);
                    matches.find(cx, JsonRef::Dom(place.1), &mut text)?;
                }
                doc = JsonWrapper::Owned(dom);
            }
        }
        let mut paths = matches.paths;
        Ok(match paths.len() {
            0 => None,
            1 => paths.pop(),
            _ => Some(JsonDom::Array(paths)),
        })
    }
}

/// A value as an array: what is none becomes the only element of one.
fn array_of(value: &mut JsonDom) -> &mut json::JsonArray {
    if !value.is_array() {
        *value = JsonDom::Array(vec![std::mem::replace(value, JsonDom::Null)]);
    }
    match value {
        JsonDom::Array(array) => array,
        _ => unreachable!("it was made one"),
    }
}

/// Adds a value that the last leg of a path names and that is not there.
fn insert_at(parent: &mut JsonDom, leg: &PathLeg, value: JsonDom) {
    match (leg, &mut *parent) {
        (PathLeg::ArrayCell(index), JsonDom::Array(array)) => {
            array.insert(index.position(array.len()).position, value);
        }
        (PathLeg::ArrayCell(index), _) if !leg.is_autowrap() => {
            let position = index.position(1).position;
            array_of(parent).insert(position, value);
        }
        (PathLeg::Member(name), JsonDom::Object(object)) => object.add(name.clone(), value),
        _ => {}
    }
}

/// What `JSON_SEARCH` has found.
struct Matches {
    /// The string that is looked at, and the LIKE that looks at it.
    like: (ItemId, ItemId),
    one: bool,
    paths: Vec<JsonDom>,
    seen: std::collections::HashSet<Box<[u8]>>,
}

impl Matches {
    fn is_done(&self) -> bool {
        self.one && !self.paths.is_empty()
    }

    /// `find_matches`
    fn find(&mut self, cx: &mut EvalContext, value: JsonRef, path: &mut Vec<u8>) -> Result<(), Reported> {
        if self.is_done() {
            return Ok(());
        }
        let length = path.len();
        match value.scalar() {
            json::Scalar::String(text) => {
                let items = cx.items;
                let ItemKind::Cache(source) = &items[self.like.0].kind else {
                    unreachable!("resolving made it a cache");
                };
                let text = SqlString::from_bytes(text, my_charset_utf8mb4_bin);
                *source.value.borrow_mut() = Some(CachedValue::String(text));
                if cx.val_int(self.like.1)?.unwrap_or(0) != 0 && self.seen.insert(path.as_slice().into()) {
                    self.paths.push(JsonDom::String(path.as_slice().into()));
                }
            }
            json::Scalar::Object => {
                for (key, value) in value.members() {
                    PathLeg::Member(key.into()).write(path);
                    self.find(cx, value, path)?;
                    path.truncate(length);
                }
            }
            json::Scalar::Array => {
                for i in 0..value.length() {
                    path.extend(format!("[{i}]").bytes());
                    self.find(cx, value.at(i), path)?;
                    path.truncate(length);
                }
            }
            _ => {}
        }
        Ok(())
    }
}

impl FuncImpl for ItemJsonFunc {
    fn func_name(&self) -> &'static str {
        match self.kind {
            JsonKind::Cast => "cast_as_json",
            JsonKind::Keys => "json_keys",
            JsonKind::Extract => "json_extract",
            JsonKind::ArrayAppend => "json_array_append",
            JsonKind::Insert => "json_insert",
            JsonKind::ArrayInsert => "json_array_insert",
            JsonKind::Set => "json_set",
            JsonKind::Replace => "json_replace",
            JsonKind::Array => "json_array",
            JsonKind::Object => "json_object",
            JsonKind::Search => "json_search",
            JsonKind::Remove => "json_remove",
            JsonKind::MergePreserve => "json_merge_preserve",
            JsonKind::MergePatch => "json_merge_patch",
        }
    }
    fn functype(&self) -> Functype {
        match self.kind {
            JsonKind::Extract => Functype::JsonExtract,
            JsonKind::Array => Functype::JsonArray,
            JsonKind::Object => Functype::JsonObject,
            JsonKind::Search => Functype::JsonSearch,
            _ => Functype::Unknown,
        }
    }
    fn base(&self) -> Base {
        Base::Json
    }
    fn null_on_null(&self) -> bool {
        !self.modifies() && !matches!(self.kind, JsonKind::Array | JsonKind::Object)
    }
    fn not_null_tables(&self, items: &Items, args: &[ItemId]) -> Option<TableMap> {
        // The values may be NULL, document and paths may not.
        let needed = args.iter().enumerate().filter(|(i, _)| *i == 0 || i % 2 == 1);
        self.modifies()
            .then(|| needed.fold(0, |map, (_, &a)| map | items[a].base.not_null_tables))
    }
    fn resolve_type(
        &mut self,
        cx: &mut ResolveContext,
        me: &mut ItemBase,
        args: &mut [ItemId],
    ) -> Result<(), Reported> {
        cx.reject_args(self.func_name(), args, FieldType::Vector)?;
        me.nullable = true;
        match self.kind {
            JsonKind::Array | JsonKind::Object => cx.param_type_is_default(args, FieldType::Varchar)?,
            JsonKind::MergePreserve | JsonKind::MergePatch => cx.param_type_is_default(args, FieldType::Json)?,
            JsonKind::Cast => cx.propagate_inherited_type(args[0], cx.type_properties(FieldType::Json))?,
            _ if self.modifies() => {
                for (i, &arg) in args.iter().enumerate() {
                    let is_path = i % 2 == 1;
                    cx.param_type_is_default(&[arg], if is_path { FieldType::Varchar } else { FieldType::Json })?;
                    if i > 0 && !is_path {
                        cx.mark_json_as_scalar(arg);
                    }
                }
            }
            _ => cx.json_param_types(args, 0..1)?,
        }
        if self.kind == JsonKind::Search {
            // `Item_func_json_search::fix_fields`
            if args.len() > 3 && !cx.base(args[3]).const_item() {
                return Err(cx.thd.my_error(errors::ER_WRONG_ARGUMENTS, &["ESCAPE".into()]));
            }
            let empty = Item::string(Vec::new(), my_charset_utf8mb4_bin, Derivation::Coercible);
            let empty = cx.items.add(empty);
            let source = cx.items.new_cache(empty);
            // Its value changes: it is no constant.
            cx.items[source].base.used_tables = RAND_TABLE_BIT;
            let operands = [Some(source), Some(args[2]), args.get(3).copied()];
            let like = Item::func(Box::new(ItemFuncLike::default()), operands.into_iter().flatten());
            let mut like = cx.items.add(like);
            cx.fix_fields(&mut like)?;
            self.like = Some((source, like));
        }
        Ok(())
    }
    fn val_json<'b>(
        &self,
        cx: &mut EvalContext,
        _me: &ItemBase,
        args: &[ItemId],
        buf: &'b mut SqlString,
    ) -> Val<JsonWrapper<'b>> {
        let name = self.func_name();
        let dom = match self.kind {
            JsonKind::Cast => {
                if matches!(cx.items[args[0]].base.data_type, FieldType::Null) {
                    return Ok(None);
                }
                if cx.items[args[0]].base.data_type == FieldType::Json {
                    return cx.val_json(args[0], buf);
                }
                match cx.json_is_valid(args[0], 0, name, false)? {
                    Validity::Valid(dom) => Some(dom),
                    Validity::Null => None,
                    Validity::Invalid => return cx.json_atom(args[0], name, buf),
                }
            }
            JsonKind::Array => {
                let values = args.iter().map(|&arg| cx.json_atom_or_null(arg, name));
                Some(JsonDom::Array(values.collect::<Result<_, _>>()?))
            }
            JsonKind::Object => {
                let mut object = JsonObject::default();
                for pair in args.as_chunks::<2>().0 {
                    let key = cx.json_member_name(pair[0])?;
                    object.add(key, cx.json_atom_or_null(pair[1], name)?);
                }
                Some(JsonDom::Object(object))
            }
            JsonKind::Search => self.search(cx, args)?,
            JsonKind::MergePatch => self.merge_patch(cx, args)?,
            JsonKind::MergePreserve => {
                let mut result: Option<JsonDom> = None;
                for i in 0..args.len() {
                    let mut buf = Buf::new();
                    let Some(next) = cx.get_json_wrapper(args, i, name, &mut buf)? else {
                        return Ok(None);
                    };
                    let next = cx.into_dom(next)?;
                    result = Some(match result {
                        Some(before) => json::merge_doms(before, next),
                        None => next,
                    });
                }
                result
            }
            _ if self.partial_update.get() => {
                let mut row = Buf::new();
                let Some(doc) = cx.get_json_wrapper(args, 0, name, &mut row)? else {
                    return Ok(None);
                };
                let JsonWrapper::Ref(JsonRef::Binary(value)) = doc else {
                    // A function below has had to make a new document.
                    let doc = cx.into_dom(doc)?;
                    let new = match self.kind {
                        JsonKind::Remove => self.remove(cx, args, doc)?,
                        _ => self.modify(cx, args, doc, 1)?,
                    };
                    return Ok(new.map(JsonWrapper::Owned));
                };
                let mut shadow = Shadow::default();
                let copied = value.raw_binary(&mut shadow.document);
                copied.map_err(|e| json_error(cx.thd, e))?;
                let Some(left) = self.update_in_place(cx, args, &mut shadow)? else {
                    return Ok(None);
                };
                if left == args.len() {
                    buf.copy_from(&shadow.document, my_charset_bin);
                    return Ok(Some(json::parse_binary(buf.as_bytes()).into()));
                }
                let doc = cx.into_dom(json::parse_binary(&shadow.document).into())?;
                self.modify(cx, args, doc, left)?
            }
            _ => {
                let Some(mut doc) = cx.get_json_wrapper(args, 0, name, buf)? else {
                    return Ok(None);
                };
                match self.kind {
                    JsonKind::Extract => return self.extract(cx, args, doc),
                    JsonKind::Keys => {
                        let mut at = Some(doc.get());
                        if args.len() > 1 {
                            let Some(path) = self.paths.get(cx, args, 1, true)? else {
                                return Ok(None);
                            };
                            at = seek(cx, &mut doc, &path, false, true)?.first().copied();
                        }
                        at.filter(|v| v.json_type() == JsonType::Object).map(|v| {
                            let keys = v.members().map(|(key, _)| JsonDom::String(key.into()));
                            JsonDom::Array(keys.collect())
                        })
                    }
                    JsonKind::Remove => {
                        let doc = cx.into_dom(doc)?;
                        self.remove(cx, args, doc)?
                    }
                    _ => {
                        let doc = cx.into_dom(doc)?;
                        self.modify(cx, args, doc, 1)?
                    }
                }
            }
        };
        Ok(dom.map(JsonWrapper::Owned))
    }
    fn print(&self, p: &mut Printer, _me: &ItemBase, args: &[ItemId]) {
        if self.kind == JsonKind::Cast {
            p.text("cast(");
            p.item(args[0]);
            return p.text(" as json)");
        }
        p.text(self.func_name());
        p.text("(");
        p.args(args);
        p.text(")");
    }
    fn cleanup(&self) {
        self.paths.clear();
        self.one_or_all.0.set(None);
    }
    func_boilerplate!();
}

/// `Item_func_json_schema_valid`, `Item_func_json_schema_validation_report`
#[derive(Default)]
pub struct ItemFuncJsonSchema {
    /// `JSON_SCHEMA_VALIDATION_REPORT`
    pub report: bool,
    /// `m_in_check_constraint_exec_ctx`: a document that does not keep to the schema is an error with the reason.
    pub in_check_constraint: Cell<bool>,
    /// `m_cached_schema_validator`: of a schema that is constant.
    validator: RefCell<Option<Validator>>,
}

impl Clone for ItemFuncJsonSchema {
    fn clone(&self) -> ItemFuncJsonSchema {
        ItemFuncJsonSchema::new(self.report)
    }
}

/// A regular expression of a schema.
///
/// shortcut: MySQL has it matched by `std::regex` in the syntax of ECMAScript, here it is one of ICU; the two differ in rare things only.
fn make_pattern(pattern: &[u8]) -> Option<json::json_schema::Pattern> {
    let pattern = Regexp::new(&codepoints(pattern), 0).ok()?;
    let limits = Limits {
        stack: 8_000_000,
        time: 0,
    };
    Some(Box::new(move |text| {
        matches!(pattern.find(&codepoints(text), 0, 1, limits), Ok(Some(_)))
    }))
}

fn codepoints(text: &[u8]) -> Vec<u32> {
    String::from_utf8_lossy(text).chars().map(u32::from).collect()
}

impl ItemFuncJsonSchema {
    pub fn new(report: bool) -> ItemFuncJsonSchema {
        ItemFuncJsonSchema {
            report,
            ..Default::default()
        }
    }

    fn schema_error(&self, thd: &mut session::Thd, e: &SchemaError) -> Reported {
        let name = self.func_name();
        match e {
            SchemaError::Text(argument, e) => {
                json_too_deep(thd, e);
                let args = [
                    (*argument).into(),
                    name.into(),
                    e.message.into(),
                    (e.offset as u32).into(),
                    "".into(),
                ];
                thd.my_error(errors::ER_INVALID_JSON_TEXT_IN_PARAM, &args)
            }
            SchemaError::NoObject => {
                thd.my_error(errors::ER_INVALID_JSON_TYPE, &[1.into(), name.into(), "object".into()])
            }
            SchemaError::Reference => thd.my_error(errors::ER_NOT_SUPPORTED_YET, &["references in JSON Schema".into()]),
            SchemaError::TooDeep => json_error(thd, JsonError::TooDeep),
        }
    }

    /// `do_json_schema_validation`
    fn check(&self, cx: &mut EvalContext, args: &[ItemId]) -> Val<Result<(), Report>> {
        let mut document = Buf::new();
        if cx.val_str(args[1], &mut document)?.is_none() {
            return Ok(None);
        }
        let mut kept = self.validator.borrow_mut();
        let is_const = cx.items[args[0]].base.const_item();
        if kept.is_none() || !is_const {
            let mut schema = Buf::new();
            if cx.val_str(args[0], &mut schema)?.is_none() {
                return Ok(None);
            }
            let validator = Validator::new(schema.as_bytes(), &make_pattern);
            *kept = Some(validator.map_err(|e| self.schema_error(cx.thd, &e))?);
        }
        let validator = kept.as_ref().expect("just made");
        let result = validator.validate(document.as_bytes());
        result.map(Some).map_err(|e| self.schema_error(cx.thd, &e))
    }
}

impl FuncImpl for ItemFuncJsonSchema {
    fn func_name(&self) -> &'static str {
        if self.report {
            "json_schema_validation_report"
        } else {
            "json_schema_valid"
        }
    }
    fn functype(&self) -> Functype {
        if self.report {
            Functype::JsonSchemaValidationReport
        } else {
            Functype::JsonSchemaValid
        }
    }
    fn base(&self) -> Base {
        if self.report { Base::Json } else { Base::Int }
    }
    fn init(&mut self, me: &mut ItemBase) {
        if !self.report {
            me.set_data_type_bool();
        }
    }
    fn is_bool_func(&self) -> bool {
        !self.report
    }
    fn resolve_type(
        &mut self,
        cx: &mut ResolveContext,
        me: &mut ItemBase,
        args: &mut [ItemId],
    ) -> Result<(), Reported> {
        if self.report {
            cx.reject_args(self.func_name(), args, FieldType::Vector)?;
            cx.json_param_types(args, 0..1)?;
            me.nullable = true;
        } else {
            cx.param_type_uses_non_param(args, FieldType::Varchar)?;
        }
        for (i, &arg) in args.iter().enumerate() {
            cx.check_convertible_to_json(arg, i as u32 + 1, self.func_name())?;
        }
        Ok(())
    }
    /// `evaluate_constant_json_schema`: without a schema the function is NULL.
    fn replacement(&self, cx: &mut ResolveContext, _me: ItemId, args: &mut [ItemId]) -> Result<Option<Item>, Reported> {
        if !cx.base(args[0]).const_item() {
            return Ok(None);
        }
        let mut schema = SqlString::default();
        if cx
            .eval_const(&[args[0]], |cx| cx.val_str(args[0], &mut schema))?
            .is_none()
        {
            return Ok(Some(Item::null()));
        }
        let validator = Validator::new(schema.as_bytes(), &make_pattern);
        *self.validator.borrow_mut() = Some(validator.map_err(|e| self.schema_error(cx.thd, &e))?);
        Ok(None)
    }
    fn int_op(&self, cx: &mut EvalContext, _me: &ItemBase, args: &[ItemId]) -> Val<i64> {
        match self.check(cx, args)? {
            Some(Err(report)) if self.in_check_constraint.get() => {
                let reason = report.human_readable_reason();
                let code = errors::ER_JSON_SCHEMA_VALIDATION_ERROR_WITH_DETAILED_REPORT;
                Err(cx.thd.my_error(code, &[(&reason).into()]))
            }
            result => Ok(result.map(|r| r.is_ok() as i64)),
        }
    }
    fn val_json<'b>(
        &self,
        cx: &mut EvalContext,
        _me: &ItemBase,
        args: &[ItemId],
        _buf: &'b mut SqlString,
    ) -> Val<JsonWrapper<'b>> {
        let Some(result) = self.check(cx, args)? else {
            return Ok(None);
        };
        let mut object = JsonObject::default();
        object.add(*b"valid", JsonDom::Boolean(result.is_ok()));
        if let Err(report) = result {
            let mut add = |key: &[u8], value: String| object.add(key, JsonDom::String(value.into_bytes().into()));
            add(b"reason", report.human_readable_reason());
            add(b"schema-location", report.schema_location);
            add(b"schema-failed-keyword", report.schema_failed_keyword.into());
            add(b"document-location", report.document_location);
        }
        Ok(Some(JsonDom::Object(object).into()))
    }
    func_boilerplate!();
}
