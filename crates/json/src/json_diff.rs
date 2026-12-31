// Copyright (c) 2017, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql-common/json_diff.h, sql-common/json_diff.cc.

//! Changes of a document by their paths, as they stand in the binary log.

use crate::json_path::{JsonPath, PathLeg, parse_path};
use crate::{JsonDom, JsonError, JsonRef, Value, parse_binary};

/// `enum_json_diff_operation`
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Operation {
    Replace,
    Insert,
    Remove,
}

/// `Json_diff`
#[derive(Clone, Debug)]
pub struct JsonDiff {
    pub path: JsonPath,
    pub operation: Operation,
    /// None for what is removed.
    pub value: Option<JsonDom>,
}

/// `net_store_length`
fn write_length_and_string(to: &mut Vec<u8>, from: &[u8]) {
    let length = from.len();
    match length {
        0..251 => to.push(length as u8),
        251..0x1_0000 => {
            to.push(252);
            to.extend(&length.to_le_bytes()[..2]);
        }
        0x1_0000..0x100_0000 => {
            to.push(253);
            to.extend(&length.to_le_bytes()[..3]);
        }
        _ => {
            to.push(254);
            to.extend(length.to_le_bytes());
        }
    }
    to.extend(from);
}

fn read_length_and_string<'a>(from: &mut &'a [u8]) -> Option<&'a [u8]> {
    let (&first, rest) = from.split_first()?;
    let n = match first {
        0..=250 => 0,
        252 => 2,
        253 => 3,
        254 => 8,
        _ => return None,
    };
    let length = if n == 0 {
        first as usize
    } else {
        rest.get(..n)?.iter().rev().fold(0, |v, &b| v << 8 | b as usize)
    };
    let rest = &rest[n..];
    let text = rest.get(..length)?;
    *from = &rest[length..];
    Some(text)
}

impl JsonDiff {
    /// `write_binary`
    pub fn write_binary(&self, to: &mut Vec<u8>) -> Result<(), JsonError> {
        to.push(self.operation as u8);
        let mut buf = Vec::new();
        self.path.write(&mut buf);
        write_length_and_string(to, &buf);
        if let Some(value) = &self.value {
            JsonRef::Dom(value).to_binary(&mut buf)?;
            write_length_and_string(to, &buf);
        }
        Ok(())
    }

    /// `read_json_diff`: `None`: the bytes are no change (`ER_CORRUPTED_JSON_DIFF`).
    pub fn read(from: &mut &[u8]) -> Option<JsonDiff> {
        let (&operation, rest) = from.split_first()?;
        let operation = *[Operation::Replace, Operation::Insert, Operation::Remove].get(operation as usize)?;
        *from = rest;
        let path = parse_path(read_length_and_string(from)?).ok()?;
        let mut value = None;
        if operation != Operation::Remove {
            match parse_binary(read_length_and_string(from)?) {
                Value::Error => return None,
                v => value = Some(JsonDom::from_binary(v)?),
            }
        }
        Some(JsonDiff { path, operation, value })
    }

    /// `apply_json_diff`: `false`: the document is not one that it can be a change of (`REJECTED`).
    pub fn apply(&self, dom: &mut JsonDom) -> bool {
        let value = || self.value.clone().unwrap_or(JsonDom::Null);
        if self.operation == Operation::Replace {
            let Some(old) = dom.seek_exact_mut(&self.path.legs) else {
                return false;
            };
            *old = value();
            return true;
        }
        let Some((last, parents)) = self.path.legs.split_last() else {
            return false;
        };
        let insert = self.operation == Operation::Insert;
        match (dom.seek_exact_mut(parents), last) {
            (Some(JsonDom::Object(object)), PathLeg::Member(name)) => {
                if insert {
                    let is_new = object.get(name).is_none();
                    if is_new {
                        object.add(name.clone(), value());
                    }
                    is_new
                } else {
                    object.remove(name).is_some()
                }
            }
            (Some(JsonDom::Array(array)), PathLeg::ArrayCell(index)) => {
                let index = index.position(array.len());
                if insert {
                    array.insert(index.position, value());
                } else if index.within_bounds {
                    array.remove(index.position);
                }
                insert || index.within_bounds
            }
            _ => false,
        }
    }
}

/// `Json_diff_vector::write_binary`: the changes with their length before them.
pub fn write_diffs(diffs: &[JsonDiff], to: &mut Vec<u8>) -> Result<(), JsonError> {
    let start = to.len();
    to.extend([0; 4]);
    diffs.iter().try_for_each(|diff| diff.write_binary(to))?;
    let length = (to.len() - start - 4) as u32;
    to[start..start + 4].copy_from_slice(&length.to_le_bytes());
    Ok(())
}

/// `Json_diff_vector::read_binary`
pub fn read_diffs(from: &mut &[u8]) -> Option<Vec<JsonDiff>> {
    let length = u32::from_le_bytes(*from.first_chunk()?) as usize;
    let mut bytes = from[4..].get(..length)?;
    *from = &from[4 + length..];
    let mut diffs = Vec::new();
    while !bytes.is_empty() {
        diffs.push(JsonDiff::read(&mut bytes)?);
    }
    Some(diffs)
}
