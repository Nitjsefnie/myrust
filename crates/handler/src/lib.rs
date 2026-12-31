// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/handler.h, sql/table.h, sql/field.h, sql/key.h.

//! What the server and a storage engine tell each other: fields, records, keys, tables, and the traits of an engine.
//!
//! In MySQL a `Field` points into the record buffer of one `TABLE`. Here it holds offsets, belongs to the `TableShare` and is
//! given the record it works on, so that a table opened by a hundred sessions has its fields once.

mod bitmap;
mod field;
mod handler;
mod key;
mod record;
mod table;

pub use bitmap::Bitmap;
pub use field::*;
pub use handler::*;
pub use key::*;
pub use record::{BLOB_REF_LENGTH, Record};
pub use table::*;
