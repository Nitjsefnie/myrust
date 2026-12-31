// Copyright (c) 2017, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql-common/json_dom.cc (Json_wrapper::attempt_binary_update, binary_remove), sql-common/json_binary.cc
// (Value::update_in_shadow, remove_in_shadow).

//! Changing a document where it lies: only the bytes of the new value and of its entry differ afterwards.

use crate::json_binary::*;
use crate::json_path::{JsonPath, PathLeg};
use crate::{JsonError, JsonRef};

/// `Binary_diff`: a stretch of the document that has changed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BinaryDiff {
    pub offset: usize,
    pub length: usize,
}

/// The document as it will be, and what of it is new.
#[derive(Clone, Debug, Default)]
pub struct Shadow {
    pub document: Vec<u8>,
    pub diffs: Vec<BinaryDiff>,
}

/// The place of a container in the document.
struct Parent {
    start: usize,
    count: usize,
    is_large: bool,
    value_entry: usize,
}

impl Shadow {
    pub fn new(document: &[u8]) -> Shadow {
        Shadow {
            document: document.into(),
            diffs: Vec::new(),
        }
    }

    /// `attempt_binary_update`: `None`: it cannot be done in place; else whether the document has changed. `replace`: only a value that is
    /// there gets a new one (`JSON_REPLACE`), else a missing one has to be added, which is not done in place.
    pub fn update(&mut self, path: &JsonPath, new_value: JsonRef, replace: bool) -> Result<Option<bool>, JsonError> {
        let Some((last, parents)) = path.legs.split_last() else {
            return Ok(None);
        };
        let hits = parse_binary(&self.document).seek_no_dup_elimination(parents, false, true);
        let Some(parent) = hits.first() else {
            return Ok(Some(false));
        };
        let unchanged = |partially: bool| Ok(partially.then_some(false));
        let (parent, pos) = match (parent, last) {
            (Value::Container(c), PathLeg::Member(name)) if c.is_object => match c.lookup_index(name) {
                Some(pos) => (c, pos),
                None => return unchanged(replace),
            },
            (Value::Container(c), PathLeg::ArrayCell(index)) if !c.is_object => {
                let index = index.position(c.count);
                if !index.within_bounds {
                    return unchanged(replace);
                }
                (c, index.position)
            }
            (Value::Container(c), _) => return unchanged(!c.is_object || replace),
            // `$.a[0]` where `$.a` is no array is `$.a` itself: that takes the whole way.
            _ => return unchanged(replace || !matches!(last, PathLeg::ArrayCell(_))),
        };
        // `space_needed`
        let mut value = Vec::new();
        new_value.to_binary(&mut value)?;
        let is_large = parent.is_large;
        let entry_size = value_entry_size(is_large);
        let mut entry = [0u8; 5];
        let mut data = None;
        if inlined_type(value[0], is_large) {
            let dom = new_value.to_dom().ok_or(JsonError::InvalidBinary)?;
            attempt_inline_value(&dom, &mut entry, 0, is_large);
        } else {
            let Some(offset) = parent.has_space(pos, value.len() - 1) else {
                return Ok(None);
            };
            entry[0] = value[0];
            write_offset_or_size(&mut entry[1..], offset, is_large);
            data = Some((parent.start + offset, &value[1..]));
        }
        let entry_offset = parent.start + parent.value_entry_offset(pos);
        let mut changed = false;
        for (offset, new) in data.into_iter().chain([(entry_offset, &entry[..entry_size])]) {
            let place = &mut self.document[offset..offset + new.len()];
            if place != new {
                place.copy_from_slice(new);
                self.diffs.push(BinaryDiff {
                    offset,
                    length: new.len(),
                });
                changed = true;
            }
        }
        Ok(Some(changed))
    }

    /// `binary_remove`: whether there was such a value.
    pub fn remove(&mut self, path: &JsonPath) -> bool {
        let Some((last, parents)) = path.legs.split_last() else {
            return false;
        };
        let hits = parse_binary(&self.document).seek_no_dup_elimination(parents, false, true);
        let (c, pos) = match (hits.first(), last) {
            (Some(Value::Container(c)), PathLeg::Member(name)) if c.is_object => (c, c.lookup_index(name)),
            (Some(Value::Container(c)), PathLeg::ArrayCell(index)) if !c.is_object => {
                let index = index.position(c.count);
                (c, index.within_bounds.then_some(index.position))
            }
            _ => return false,
        };
        let Some(pos) = pos else {
            return false;
        };
        let key_entry = c.is_object.then(|| c.start + c.key_entry_offset(pos));
        let end = c.start + c.value_entry_offset(c.count);
        let parent = Parent {
            start: c.start,
            count: c.count,
            is_large: c.is_large,
            value_entry: c.start + c.value_entry_offset(pos),
        };
        let next_value_entry = parent.value_entry + value_entry_size(parent.is_large);
        let mut to = parent.value_entry;
        if let Some(key_entry) = key_entry {
            // The entries behind the key's move up by it, those behind the value's by both.
            let size = key_entry_size(parent.is_large);
            self.shift(key_entry + size..parent.value_entry, key_entry);
            to -= size;
        }
        self.shift(next_value_entry..end, to);
        write_offset_or_size(&mut self.document[parent.start..], parent.count - 1, parent.is_large);
        self.diffs.push(BinaryDiff {
            offset: parent.start,
            length: offset_size(parent.is_large),
        });
        true
    }

    fn shift(&mut self, from: std::ops::Range<usize>, to: usize) {
        let length = from.len();
        self.document.copy_within(from, to);
        self.diffs.push(BinaryDiff { offset: to, length });
    }
}
