// Copyright (c) 2015, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql-common/json_dom.h, sql-common/json_dom.cc.

//! A JSON document as a tree.

use crate::json_path::{JsonPath, PathLeg};
use crate::{JsonRef, Value};
use mysys::{DateVal, MyDecimal, TimeVal};
use std::borrow::Borrow;
use std::cmp::Ordering;
use std::collections::BTreeMap;
use strings::CharsetInfo;

/// The numbers of `enum_field_types` that the format knows.
pub mod field_type {
    pub const TIMESTAMP: u8 = 7;
    pub const DATE: u8 = 10;
    pub const TIME: u8 = 11;
    pub const DATETIME: u8 = 12;
    pub const VARCHAR: u8 = 15;
    pub const BIT: u8 = 16;
    pub const NEWDECIMAL: u8 = 246;
    pub const TINY_BLOB: u8 = 249;
    pub const MEDIUM_BLOB: u8 = 250;
    pub const LONG_BLOB: u8 = 251;
    pub const BLOB: u8 = 252;
    pub const VAR_STRING: u8 = 253;
    pub const STRING: u8 = 254;
}

pub type JsonArray = Vec<JsonDom>;

/// `Json_dom` and its subclasses. MySQL's parent pointers are not kept: whoever needs a place remembers the way to it.
#[derive(Clone, Debug)]
pub enum JsonDom {
    Null,
    Boolean(bool),
    Int(i64),
    Uint(u64),
    Double(f64),
    Decimal(Box<MyDecimal>),
    /// In utf8mb4.
    String(Box<[u8]>),
    Object(JsonObject),
    Array(JsonArray),
    Date(DateVal),
    Time(TimeVal),
    /// `Json_datetime`: the packed form (`TIME_to_longlong_packed`).
    Datetime(i64),
    Timestamp(i64),
    /// A value of another type of SQL, with the number of that type.
    Opaque(u8, Box<[u8]>),
}

/// A key as it is ordered: a shorter one is less (`Json_key_comparator`).
#[derive(Clone, Debug)]
struct Key(Box<[u8]>);

trait KeyBytes {
    fn bytes(&self) -> &[u8];
}

impl KeyBytes for Key {
    fn bytes(&self) -> &[u8] {
        &self.0
    }
}

impl KeyBytes for &[u8] {
    fn bytes(&self) -> &[u8] {
        self
    }
}

impl<'a> Borrow<dyn KeyBytes + 'a> for Key {
    fn borrow(&self) -> &(dyn KeyBytes + 'a) {
        self
    }
}

impl Ord for dyn KeyBytes + '_ {
    fn cmp(&self, other: &Self) -> Ordering {
        let (a, b) = (self.bytes(), other.bytes());
        a.len().cmp(&b.len()).then_with(|| a.cmp(b))
    }
}

impl PartialOrd for dyn KeyBytes + '_ {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl PartialEq for dyn KeyBytes + '_ {
    fn eq(&self, other: &Self) -> bool {
        self.bytes() == other.bytes()
    }
}

impl Eq for dyn KeyBytes + '_ {}

impl Ord for Key {
    fn cmp(&self, other: &Self) -> Ordering {
        (self as &dyn KeyBytes).cmp(other as &dyn KeyBytes)
    }
}

impl PartialOrd for Key {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl PartialEq for Key {
    fn eq(&self, other: &Self) -> bool {
        self.0 == other.0
    }
}

impl Eq for Key {}

/// `Json_object`
#[derive(Clone, Debug, Default)]
pub struct JsonObject(BTreeMap<Key, JsonDom>);

impl JsonObject {
    /// `add_alias`: a key that is there gets the new value.
    pub fn add(&mut self, key: impl Into<Box<[u8]>>, value: JsonDom) {
        self.0.insert(Key(key.into()), value);
    }

    pub fn get(&self, key: &[u8]) -> Option<&JsonDom> {
        self.0.get(&key as &dyn KeyBytes)
    }

    pub fn get_mut(&mut self, key: &[u8]) -> Option<&mut JsonDom> {
        self.0.get_mut(&key as &dyn KeyBytes)
    }

    pub fn remove(&mut self, key: &[u8]) -> Option<JsonDom> {
        self.0.remove(&key as &dyn KeyBytes)
    }

    /// `cardinality`
    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn clear(&mut self) {
        self.0.clear();
    }

    pub fn iter(&self) -> impl DoubleEndedIterator<Item = (&[u8], &JsonDom)> {
        self.0.iter().map(|(k, v)| (&*k.0, v))
    }

    pub fn iter_mut(&mut self) -> impl Iterator<Item = (&[u8], &mut JsonDom)> {
        self.0.iter_mut().map(|(k, v)| (&*k.0, v))
    }

    pub(crate) fn members(&self) -> Members<'_> {
        Members(self.0.iter())
    }

    /// `consume`: the values of a key that both have are merged.
    pub fn consume(&mut self, other: JsonObject) {
        for (key, value) in other.0 {
            let merged = match self.0.remove(&key) {
                Some(mine) => merge_doms(mine, value),
                None => value,
            };
            self.0.insert(key, merged);
        }
    }

    /// `merge_patch`, as RFC 7396 says.
    pub fn merge_patch(&mut self, patch: JsonObject) {
        for (key, value) in patch.0 {
            match value {
                JsonDom::Null => {
                    self.0.remove(&key);
                }
                JsonDom::Object(patch) => {
                    let mut target = match self.0.remove(&key) {
                        Some(JsonDom::Object(object)) => object,
                        _ => JsonObject::default(),
                    };
                    target.merge_patch(patch);
                    self.0.insert(key, JsonDom::Object(target));
                }
                value => {
                    self.0.insert(key, value);
                }
            }
        }
    }
}

/// The members of a tree's object, in their order.
#[derive(Clone)]
pub struct Members<'a>(std::collections::btree_map::Iter<'a, Key, JsonDom>);

impl<'a> Iterator for Members<'a> {
    type Item = (&'a [u8], &'a JsonDom);
    fn next(&mut self) -> Option<Self::Item> {
        self.0.next().map(|(k, v)| (&*k.0, v))
    }
}

/// `merge_doms`: `JSON_MERGE_PRESERVE` of two values.
pub fn merge_doms(left: JsonDom, right: JsonDom) -> JsonDom {
    let wrap = |dom| match dom {
        JsonDom::Array(array) => array,
        other => vec![other],
    };
    match (left, right) {
        (JsonDom::Object(mut left), JsonDom::Object(right)) => {
            left.consume(right);
            JsonDom::Object(left)
        }
        (left, right) => {
            let mut left = wrap(left);
            left.extend(wrap(right));
            JsonDom::Array(left)
        }
    }
}

impl JsonDom {
    /// `Json_dom::parse(const json_binary::Value &)`. `None`: the bytes are no JSON (`ER_INVALID_JSON_BINARY_DATA`).
    pub fn from_binary(v: Value) -> Option<JsonDom> {
        Some(match v {
            Value::Container(c) if c.is_object => {
                let mut object = JsonObject::default();
                for i in 0..c.count {
                    object.add(c.key(i)?, JsonDom::from_binary(c.element(i))?);
                }
                JsonDom::Object(object)
            }
            Value::Container(c) => {
                let elements = (0..c.count).map(|i| JsonDom::from_binary(c.element(i)));
                JsonDom::Array(elements.collect::<Option<_>>()?)
            }
            scalar => JsonRef::Binary(scalar).scalar().to_dom()?,
        })
    }

    pub fn is_array(&self) -> bool {
        matches!(self, JsonDom::Array(_))
    }

    pub fn is_scalar(&self) -> bool {
        !matches!(self, JsonDom::Array(_) | JsonDom::Object(_))
    }

    /// `depth`
    pub fn depth(&self) -> usize {
        match self {
            JsonDom::Array(array) => 1 + array.iter().map(JsonDom::depth).max().unwrap_or(0),
            JsonDom::Object(object) => 1 + object.0.values().map(JsonDom::depth).max().unwrap_or(0),
            _ => 1,
        }
    }

    /// `Json_dom::seek`: what the first `legs` legs of the path lead to, each value once.
    pub fn seek<'a>(&'a self, legs: &[PathLeg], auto_wrap: bool, only_need_one: bool) -> Vec<&'a JsonDom> {
        let mut search = Search {
            auto_wrap,
            only_need_one,
            seen: path_gives_duplicates(legs, auto_wrap).then(Default::default),
            hits: Vec::new(),
        };
        search.find_child_doms(self, legs);
        search.hits
    }

    /// The value at the end of a path that names one place; no wrapping.
    pub fn seek_exact_mut(&mut self, legs: &[PathLeg]) -> Option<&mut JsonDom> {
        self.seek_one_mut(legs, false)
    }

    /// The value at the end of a path without wildcards.
    pub fn seek_one_mut(&mut self, legs: &[PathLeg], auto_wrap: bool) -> Option<&mut JsonDom> {
        let mut dom = self;
        for leg in legs {
            dom = match (dom, leg) {
                (dom, leg) if auto_wrap && !dom.is_array() && leg.is_autowrap() => dom,
                (JsonDom::Array(array), PathLeg::ArrayCell(index)) => {
                    let i = index.position(array.len());
                    array.get_mut(i.within_bounds.then_some(i.position)?)?
                }
                (JsonDom::Object(object), PathLeg::Member(name)) => object.get_mut(name)?,
                _ => return None,
            };
        }
        Some(dom)
    }

    /// Goes through the values that the path leads to, with the way to each (`get_location`). `f` answers whether to go on.
    pub fn walk<'a>(&'a self, path: &mut JsonPath, f: &mut dyn FnMut(&'a JsonDom, &JsonPath) -> bool) -> bool {
        if !f(self, path) {
            return false;
        }
        match self {
            JsonDom::Array(array) => array.iter().enumerate().all(|(i, child)| {
                path.legs.push(PathLeg::cell(i));
                let go_on = child.walk(path, f);
                path.legs.pop();
                go_on
            }),
            JsonDom::Object(object) => object.members().all(|(key, child)| {
                path.legs.push(PathLeg::Member(key.into()));
                let go_on = child.walk(path, f);
                path.legs.pop();
                go_on
            }),
            _ => true,
        }
    }
}

struct Search<'a> {
    auto_wrap: bool,
    only_need_one: bool,
    /// The values found, by their places, where a path can lead to one of them twice.
    seen: Option<std::collections::HashSet<*const JsonDom>>,
    hits: Vec<&'a JsonDom>,
}

impl<'a> Search<'a> {
    fn is_done(&self) -> bool {
        self.only_need_one && !self.hits.is_empty()
    }

    fn find_child_doms(&mut self, mut dom: &'a JsonDom, mut legs: &[PathLeg]) {
        while let Some((leg, next)) = legs.split_first() {
            let wraps = self.auto_wrap && leg.is_autowrap();
            match (leg, dom) {
                (PathLeg::ArrayCell(index), JsonDom::Array(array)) => {
                    let i = index.position(array.len());
                    if !i.within_bounds {
                        return;
                    }
                    dom = &array[i.position];
                }
                (PathLeg::ArrayRange(..) | PathLeg::ArrayCellWildcard, JsonDom::Array(array)) => {
                    for child in &array[leg.array_range(array.len())] {
                        self.find_child_doms(child, next);
                        if self.is_done() {
                            return;
                        }
                    }
                    return;
                }
                (PathLeg::ArrayCell(_) | PathLeg::ArrayRange(..), _) if wraps => {}
                (PathLeg::Ellipsis, _) => {
                    // Legs that lead to the same value again are gone over at once.
                    let mut rest = next;
                    while let (true, Some((leg, after))) = (self.seen.is_some(), rest.split_first()) {
                        if matches!(leg, PathLeg::Ellipsis) {
                            legs = rest;
                        } else if !self.auto_wrap || dom.is_array() || !leg.is_autowrap() {
                            break;
                        }
                        rest = after;
                    }
                    self.find_child_doms(dom, rest);
                    let mut children: Box<dyn Iterator<Item = &'a JsonDom>> = match dom {
                        JsonDom::Array(array) => Box::new(array.iter()),
                        JsonDom::Object(object) => Box::new(object.members().map(|m| m.1)),
                        _ => return,
                    };
                    while !self.is_done()
                        && let Some(child) = children.next()
                    {
                        self.find_child_doms(child, legs);
                    }
                    return;
                }
                (PathLeg::Member(name), JsonDom::Object(object)) => match object.get(name) {
                    Some(child) => dom = child,
                    None => return,
                },
                (PathLeg::MemberWildcard, JsonDom::Object(object)) => {
                    for (_, child) in object.members() {
                        self.find_child_doms(child, next);
                        if self.is_done() {
                            return;
                        }
                    }
                    return;
                }
                _ => return,
            }
            legs = next;
        }
        if self.seen.as_mut().is_none_or(|seen| seen.insert(dom)) {
            self.hits.push(dom);
        }
    }
}

/// `path_gives_duplicates`
pub(crate) fn path_gives_duplicates(legs: &[PathLeg], auto_wrap: bool) -> bool {
    let mut legs = legs.iter();
    legs.any(|leg| matches!(leg, PathLeg::Ellipsis))
        && legs.any(|leg| matches!(leg, PathLeg::Ellipsis) || auto_wrap && leg.is_autowrap())
}

/// `Json_array::sort`
pub fn sort(array: &mut [JsonDom], cs: Option<&CharsetInfo>) {
    array.sort_unstable_by(|a, b| JsonRef::Dom(a).compare(JsonRef::Dom(b), cs));
}

/// `Json_array::remove_duplicates`: sorts, too.
pub fn remove_duplicates(array: &mut JsonArray, cs: Option<&CharsetInfo>) {
    sort(array, cs);
    array.dedup_by(|a, b| JsonRef::Dom(a).compare(JsonRef::Dom(b), cs).is_eq());
}
