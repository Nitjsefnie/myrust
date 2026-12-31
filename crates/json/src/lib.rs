// Copyright (c) 2015, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql-common/json_*.cc.

//! JSON values. [`JsonDom`] is a tree of its own; [`Value`] is a view of the binary format that lies in a table; [`JsonRef`] is either of them and
//! has every operation that only reads; [`JsonWrapper`] is one that may own its tree.
//!
//! Nothing here knows a session. What MySQL's error handlers are told comes back as a [`JsonError`] or a [`CoerceError`], and the caller
//! makes the error or warning of it.

#![allow(non_upper_case_globals)] // types keep the names they have in MySQL

mod error;
pub mod json_binary;
pub mod json_diff;
mod json_dom;
mod json_hash;
mod json_parse;
mod json_path;
pub mod json_schema;
mod json_update;
mod json_wrapper;

pub use error::{CoerceError, Coerced, JsonError, ParseError};
pub use json_binary::{Value, parse_binary};
pub use json_dom::{JsonArray, JsonDom, JsonObject, Members, field_type, merge_doms, remove_duplicates, sort};
pub use json_hash::{Hasher, XxhHasher, calculate_etag_for_json, hash_hex};
pub use json_parse::{Handler, JSON_DOCUMENT_MAX_DEPTH, is_valid_json_syntax, parse, read};
pub use json_path::{ArrayIndex, JsonPath, PathLeg, clone_without_autowrapping, is_ecmascript_identifier, parse_path};
pub use json_update::{BinaryDiff, Shadow};
pub use json_wrapper::{JsonRef, JsonType, JsonWrapper, Scalar, double_quote, json_wrapper_contains};
