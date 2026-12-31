// Copyright (c) 2014, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/dd/.

//! The data dictionary: its objects, their serialized form, and what keeps them.

pub mod cache;
pub mod object_id;
pub mod properties;
pub mod rj;
pub mod sdi;
pub mod types;

pub use cache::{AbstractTable, DictionaryClient, Kind};
pub use object_id::{INVALID_OBJECT_ID, ObjectId, TablespaceId};
pub use properties::Properties;
pub use types::*;
